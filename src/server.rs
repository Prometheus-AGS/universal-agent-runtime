#![deny(clippy::unwrap_used, clippy::expect_used)]

use crate::uar::security::credential_capture::AuthenticatedCredentialCapture;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{any, get, post},
};
use chrono::Utc;
use futures::{FutureExt as _, StreamExt as _};
use http_body_util::BodyExt as _;
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

use tower_http::cors::{Any, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
mod lifecycle_graph;
mod lifecycle_snapshot;
mod process_signals;

use tracing::{Instrument, info, warn};

use crate::AppState;
use crate::config_manager::ConfigManager;
#[cfg(feature = "response-quality")]
use crate::llm::Orchestrator;
use crate::mcp::registry::McpRegistry;
use crate::normalized::NormalizedEvent as DriverEvent;
use crate::session::SessionStore;
use crate::uar::api::run_events::{
    PublicReadRefusal, PublicRunReadError, checked_public_run, checked_retained_knowledge,
    guard_finite_json, observer_history,
};
use crate::uar::api::sse::{
    enrich_agui_spec_payload, guard_knowledge_frames, guard_public_frames, to_agui_event, to_agui_spec_event,
    to_runtime_entity_event,
};
use crate::uar::settings::resilience_policy::{PolicySource, ResiliencePolicy};
use crate::uar::telemetry::metrics as telemetry_metrics;
use crate::uar::{
    self,
    defaults::{ensure_default_knowledge_base, seed_builtin_agents},
    domain::events::MemoryItem,
    governance::engine::GovernanceEngine,
    memory::{
        MemoryService,
        auto_capture::{self, ConversationMessage},
        context_builder,
    },
    persistence::PersistenceLayer,
    prompt_cache::{PromptCacheProvider, SurrealMemPromptCacheProvider},
    rag::{
        authority::{KnowledgeBlocked, KnowledgeLease}, chunking::ChunkingStrategy, ingest::IngestService,
        ingestion_worker::IngestionWorkerPool,
    },
    runtime::{
        actor::system::ActorCollaboration,
        manager::{RunManager, StreamEvent},
        matching::vector::VectorMatcher,
        native_skill::NativeSkillRegistry,
        skills::{
            SkillService,
            storage::{
                DatabaseStorageProvider, FilesystemStorageProvider, SkillStorageProvider,
                standard_agent_skills_dir,
            },
        },
    },
    security::{
        api_keys::ApiKeyService,
        claims::UserContext,
        sidecar_guard::{SidecarGuard, SidecarLaunchToken},
    },
};

type ShutdownCleanup = Arc<dyn Fn() + Send + Sync + 'static>;
mod lifecycle_auto_reconnect;
mod lifecycle_control;
mod lifecycle_reconnect;
pub use lifecycle_control::{LifecycleRequest, ServerLifecycleControl};
type ShutdownAsyncCleanup =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> + Send + Sync + 'static>;

fn finalize_failed_governance_bootstrap(
    governance_mutation: &crate::uar::governance::runtime_control::GovernanceMutationHandle,
    error: &anyhow::Error,
) -> anyhow::Result<()> {
    tracing::error!(
        %error,
        "Governance/settings bootstrap failed — governance remains enabled and mutation unavailable"
    );
    governance_mutation.finalize_mutation_unavailable()?;
    Ok(())
}

#[cfg(windows)]
mod windows_service;

#[cfg(windows)]
#[doc(hidden)]
pub use windows_service::run as run_windows_service;

const SHUTDOWN_GRACEFUL_MARKER: &[u8] = b"UAR_SHUTDOWN outcome=graceful_complete\n";

/// Retained shutdown observations. No elapsed interval establishes completion.
#[derive(Clone)]
struct ShutdownCoordinator {
    supervisor: uar::runtime::lifecycle::RuntimeSupervisor,
    control: ServerLifecycleControl,
    /// A sidecar host owns reconnect decisions; a standalone server drives its own.
    host_owns_reconnect: bool,
    started: tokio_util::sync::CancellationToken,
    cleanup_complete: tokio_util::sync::CancellationToken,
    cleanup_failure: Arc<Mutex<Vec<String>>>,
    process_complete: tokio_util::sync::CancellationToken,
}

impl ShutdownCoordinator {
    fn new(_legacy_process_deadline: bool) -> Self {
        Self {
            supervisor: uar::runtime::lifecycle::RuntimeSupervisor::new("uar-host"),
            control: ServerLifecycleControl::default(),
            host_owns_reconnect: false,
            started: tokio_util::sync::CancellationToken::new(),
            cleanup_complete: tokio_util::sync::CancellationToken::new(),
            cleanup_failure: Arc::new(Mutex::new(Vec::new())),
            process_complete: tokio_util::sync::CancellationToken::new(),
        }
    }

    fn begin(&self, _legacy_timeout: Duration) {
        self.started.cancel();
    }

    fn mark_cleanup_complete(&self) {
        self.cleanup_complete.cancel();
    }

    fn record_cleanup_failure(&self, error: &anyhow::Error) {
        self.cleanup_failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(error.to_string());
    }

    fn cleanup_result(&self) -> anyhow::Result<()> {
        let failures = self
            .cleanup_failure
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "Runtime shutdown remains unconfirmed: {}",
                failures.join("; ")
            ))
        }
    }

    async fn wait_for_cleanup(&self) {
        if self.started.is_cancelled() {
            self.cleanup_complete.cancelled().await;
        }
    }

    fn complete(&self) {
        if self.started.is_cancelled()
            && !self.process_complete.is_cancelled()
            && self.cleanup_complete.is_cancelled()
            && self.cleanup_result().is_ok()
        {
            self.process_complete.cancel();
            emit_shutdown_marker_nonblocking(SHUTDOWN_GRACEFUL_MARKER);
            info!(name: "server.shutdown.graceful_complete", "Server resource closure acknowledged");
        }
    }
}

#[cfg(unix)]
fn emit_shutdown_marker_nonblocking(marker: &[u8]) {
    use std::os::unix::fs::OpenOptionsExt as _;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NONBLOCK: i32 = 0x800;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    const NONBLOCK: i32 = 0x4;
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    const NONBLOCK: i32 = 0;

    if let Ok(mut stderr) = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(NONBLOCK)
        .open("/dev/stderr")
    {
        let _ = stderr.write(marker);
    }
}

#[cfg(not(unix))]
fn emit_shutdown_marker_nonblocking(marker: &[u8]) {
    let _ = std::io::stderr().write(marker);
}

#[cfg(feature = "in-memory-backend")]
use crate::uar::persistence::providers::memory::InMemoryProvider;
#[cfg(feature = "surreal-backend")]
use crate::uar::persistence::providers::surreal::SurrealDbProvider;
#[cfg(feature = "in-memory-backend")]
use crate::uar::security::api_keys::InMemoryApiKeyStorage;

#[cfg(feature = "postgres-backend")]
use crate::uar::persistence::providers::postgres::PostgresProvider;

/// Tower middleware that enters a `tracing` span with request-scoped identifiers
/// before the request reaches the route handler. The span carries `request_id`,
/// `agent_id`, and `run_id` fields so that `UarError::into_response` captures a
/// non-empty `SpanTrace` for observability. `agent_id` and `run_id` are set to
/// `"none"` here; handlers that have them available can record them into the
/// current span with `Span::current().record(...)`.
async fn request_span_layer(request: Request, next: Next) -> Response {
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let span = tracing::info_span!(
        "http_request",
        request_id = %request_id,
        agent_id = "none",
        run_id = "none",
    );

    next.run(request).instrument(span).await
}

/// Start the Axum server with the provided configuration manager.
pub async fn start_server(config_manager: Arc<ConfigManager>) -> anyhow::Result<()> {
    start_server_with_listener(
        config_manager,
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        None,
        None,
        None,
    )
    .await
}

async fn start_server_with_listener(
    config_manager: Arc<ConfigManager>,
    listener: Option<tokio::net::TcpListener>,
    a2a_grpc_listener: Option<tokio::net::TcpListener>,
    mcp_config_path: Option<std::path::PathBuf>,
    ready: Option<tokio::sync::oneshot::Sender<std::net::SocketAddr>>,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
    process_shutdown: Option<tokio_util::sync::CancellationToken>,
    enforce_process_deadline: bool,
    launch_token: Option<SidecarLaunchToken>,
    control: Option<ServerLifecycleControl>,
    host_routes: Option<Router<AppState>>,
) -> anyhow::Result<()> {
    let mut shutdown_coordinator = ShutdownCoordinator::new(enforce_process_deadline);
    shutdown_coordinator.host_owns_reconnect = control.is_some();
    shutdown_coordinator.control = control.unwrap_or_default();
    shutdown_coordinator
        .control
        .attach(shutdown_coordinator.supervisor.handle());
    // Windows service/sidecar hosts own their SCM/inherited-input cancellation.
    // Console hosts install their own subscription; Unix also retains SIGTERM.
    let owns_os_signals = cfg!(unix) || process_shutdown.is_none();
    let process_shutdown = process_shutdown.unwrap_or_default();
    // The host task owns finalization even if its caller drops this wait.
    struct WaiterGuard(tokio_util::sync::CancellationToken);
    impl Drop for WaiterGuard {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let _waiter = WaiterGuard(process_shutdown.clone());
    let owner = tokio::spawn(async move {
        let startup_shutdown = process_shutdown.clone();
        let result = std::panic::AssertUnwindSafe(async {
            // ConfigManager owns an already-running watcher before it enters
            // this function. Register its close authority even when startup
            // was cancelled before this owner was scheduled.
            let configuration = Arc::clone(&config_manager);
            let configuration_scope = shutdown_coordinator
                .supervisor
                .register_with_finalizer("configuration", "uar-host", async move {
                    configuration.close_watchers().await
                })
                .await?;
            // Cancellation after registration remains accountable to the
            // supervisor. Do not publish readiness or start further startup
            // work once the lifecycle owner has requested cancellation.
            startup_cancellation_checkpoint(&startup_shutdown, "configuration watcher readiness")?;
            configuration_scope.mark_ready()?;
            if owns_os_signals {
                process_signals::install(
                    &shutdown_coordinator.supervisor,
                    startup_shutdown.clone(),
                )
                .await?;
            }
            startup_cancellation_checkpoint(&startup_shutdown, "server initialization")?;
            run_server_with_listener(
                config_manager,
                listener,
                a2a_grpc_listener,
                mcp_config_path,
                ready,
                http_shutdown,
                Some(process_shutdown),
                shutdown_coordinator.clone(),
                launch_token,
                host_routes,
            )
            .await
        })
        .catch_unwind()
        .await;
        shutdown_coordinator.begin(Duration::ZERO);
        if !shutdown_coordinator.cleanup_complete.is_cancelled() {
            if let Err(error) = lifecycle_graph::configure(&shutdown_coordinator.supervisor).await {
                shutdown_coordinator.record_cleanup_failure(&error);
            }
        }
        let report = shutdown_coordinator.supervisor.shutdown().await;
        if !report.released || !report.failures.is_empty() || !report.unresolved_effects.is_empty()
        {
            shutdown_coordinator.record_cleanup_failure(&anyhow::anyhow!(
                "resource closure failed: {:?}; unresolved: {:?}",
                report.failures,
                report.unresolved_effects
            ));
        }
        let result = match result {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "runtime task panicked; registered resources were finalized"
            )),
        };
        let result = result.and(shutdown_coordinator.cleanup_result());
        if result.is_ok() {
            shutdown_coordinator.complete();
        }
        result
    });
    owner
        .await
        .map_err(|error| anyhow::anyhow!("runtime owner failed: {error}"))?
}

/// A cancellation request prevents the next startup boundary from acquiring or
/// publishing another resource. The retained startup owner still runs the
/// supervisor finalizer; cancellation alone is never a release acknowledgement.
fn startup_cancellation_checkpoint(
    process_shutdown: &tokio_util::sync::CancellationToken,
    boundary: &'static str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !process_shutdown.is_cancelled(),
        "startup canceled by its lifecycle owner before {boundary}"
    );
    Ok(())
}

/// Reject the next startup transition once either the process owner has
/// requested cancellation or the startup scope has closed admission. Resources
/// already acquired remain registered and are finalized by the retained owner.
fn startup_progress_checkpoint(
    process_shutdown: Option<&tokio_util::sync::CancellationToken>,
    startup_scope: &uar::runtime::lifecycle::ResourceScope,
    boundary: &'static str,
) -> anyhow::Result<()> {
    if let Some(process_shutdown) = process_shutdown {
        startup_cancellation_checkpoint(process_shutdown, boundary)?;
    }
    anyhow::ensure!(
        !startup_scope.cancellation_token().is_cancelled(),
        "startup admission closed before {boundary}"
    );
    Ok(())
}

#[expect(clippy::expect_used, reason = "init-time fatal configuration failure")]
async fn run_server_with_listener(
    config_manager: Arc<ConfigManager>,
    listener: Option<tokio::net::TcpListener>,
    _a2a_grpc_listener: Option<tokio::net::TcpListener>,
    mcp_config_path: Option<std::path::PathBuf>,
    ready: Option<tokio::sync::oneshot::Sender<std::net::SocketAddr>>,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
    process_shutdown: Option<tokio_util::sync::CancellationToken>,
    shutdown_coordinator: ShutdownCoordinator,
    launch_token: Option<SidecarLaunchToken>,
    host_routes: Option<Router<AppState>>,
) -> anyhow::Result<()> {
    if let Some(process_shutdown) = process_shutdown.as_ref() {
        startup_cancellation_checkpoint(process_shutdown, "startup resource registration")?;
    }
    let startup_scope = shutdown_coordinator
        .supervisor
        .register("startup", "uar-host")
        .await?;
    if let Some(process_shutdown) = process_shutdown.as_ref() {
        // If cancellation won the race with registration, retain the scope so
        // the owner closes it, but do not admit initialization work into it.
        startup_cancellation_checkpoint(process_shutdown, "startup resource admission")?;
    }
    if let Some(process_shutdown) = process_shutdown.clone() {
        let cancellation_scope = startup_scope.clone();
        let scope_stopping = cancellation_scope.cancellation_token();
        startup_scope.spawn("startup-cancellation-request", async move {
            tokio::select! {
                () = process_shutdown.cancelled() => {
                    info!(name: "startup.cancellation_requested", "Startup cancellation requested; admitted initialization remains owned until it acknowledges completion");
                    cancellation_scope.close_admission();
                }
                () = scope_stopping.cancelled() => {}
            }
            Ok(())
        })?;
    }
    macro_rules! startup_checkpoint {
        ($boundary:literal) => {
            startup_progress_checkpoint(process_shutdown.as_ref(), &startup_scope, $boundary)?
        };
    }
    startup_checkpoint!("startup initialization admission");
    let startup_operation = startup_scope.admit_named("configuration-to-admission")?;
    startup_scope.run_in_scope(async {
    // UAR owns the process-level jsonwebtoken provider. Install it at the
    // shared startup funnel so in-process clients cannot initialize another
    // provider before the first authenticated request reaches middleware.
    crate::uar::security::jwt::ensure_rustcrypto_provider()
        .map_err(|error| anyhow::anyhow!("initializing JWT crypto provider: {error}"))?;
    startup_checkpoint!("JWT provider initialization");

    // Install the Prometheus recorder before anything can record a metric.
    // `metrics::with_recorder` resolves the global recorder on every macro
    // call and silently discards writes to a no-op when none is installed, so
    // any metric recorded before this point is lost — and the `Counter` handle
    // it returns stays bound to that no-op. Lazy initialisation on the first
    // `/metrics` scrape is therefore not sufficient: request metrics recorded
    // before the first scrape would never appear. Idempotent, so the binaries'
    // own startup call remains harmless.
    #[cfg(feature = "telemetry")]
    crate::uar::telemetry::metrics::init();

    let config = config_manager.current();
    config.security.validate_identity_policy().map_err(anyhow::Error::msg)?;
    let routing_policy = if launch_token.is_none() && host_routes.is_none() {
        crate::llm::task_classifier::HostRoutingPolicy::from_environment()
            .await?
            .map(Arc::new)
    } else {
        None
    };
    startup_checkpoint!("configuration validation");
    let mut llm_config = config.llm.clone();
    normalize_legacy_openai_base_url(&mut llm_config);
    info!(
        name: "llm.config.loaded",
        model = %llm_config.model,
        "LLM configuration loaded"
    );

    // Establish and seal every tool-capable network ingress before constructing
    // RunManager. Bound sockets are inert until governance finalization activates
    // their admission tokens below.
    info!(name: "startup.step", step = 1, stage = "governance_preflight", "UAR startup progress");
    let (governance_mutation, governance_gate, governance_status) =
        uar::governance::runtime_control::governance_runtime_handles(&config.server.host);
    governance_mutation.record_installed_authentication(config.security.jwt_required);
    if launch_token.is_some() {
        governance_mutation.record_host_token_authentication();
    }
    governance_mutation.declare_ingress("primary-http")?;
    let listener = match listener {
        Some(listener) => listener,
        None => {
            let addr = format!("{}:{}", config.server.host, config.server.port);
            tokio::net::TcpListener::bind(&addr).await?
        }
    };
    startup_checkpoint!("primary listener acquisition");
    info!(name: "startup.step", step = 2, stage = "primary_listener_bound", "UAR startup progress");
    let primary_addr = listener.local_addr()?;
    let agent_graph = match config.server.orchestrator_a2a_peer.as_deref() {
        None => uar::defaults::orchestrator_graph(),
        Some(endpoint) => {
            anyhow::ensure!(
                launch_token.is_none()
                    && host_routes.is_none()
                    && primary_addr.ip().is_loopback()
                    && config.server.host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
                    && !config.server.mcp_shared_transports_enabled,
                "server.orchestrator_a2a_peer requires an isolated loopback standalone host with shared MCP transports disabled"
            );
            let peer = config.a2a.trusted_peers.iter().find(|peer| peer.endpoint == endpoint)
                .ok_or_else(|| anyhow::anyhow!("server.orchestrator_a2a_peer must match a configured trusted A2A endpoint"))?;
            let url = url::Url::parse(endpoint)
                .map_err(|_| anyhow::anyhow!("server.orchestrator_a2a_peer must be an absolute loopback HTTP(S) endpoint"))?;
            let peer_is_loopback = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            anyhow::ensure!(
                peer_is_loopback && matches!(url.scheme(), "http" | "https"),
                "server.orchestrator_a2a_peer must be an absolute loopback HTTP(S) endpoint"
            );
            uar::runtime::graph::AgentGraph::builder(peer.agent_id.as_str())
                .add_node(uar::runtime::graph::AgentNode::for_configured_peer(
                    peer.agent_id.clone(),
                    peer.endpoint.clone(),
                ))
                .build()
        }
    };
    let mut ingress_proofs =
        vec![governance_mutation.register_bound_ingress("primary-http", primary_addr)?];
    // A token-authenticated sidecar exposes exactly this one listener, with
    // every request checked by the outermost guard layer.
    let sidecar_mode = launch_token.is_some();
    let bound_origin = format!("http://{primary_addr}");
    info!(name: "startup.step", step = 3, stage = "companion_listener", "UAR startup progress");
    let companion = if sidecar_mode {
        None
    } else {
        bind_companion_listener(&config.server.host, primary_addr.port()).await
    };
    startup_checkpoint!("companion listener acquisition");
    if let Some(companion_listener) = &companion {
        governance_mutation.declare_ingress("companion-http")?;
        ingress_proofs.push(
            governance_mutation
                .register_bound_ingress("companion-http", companion_listener.local_addr()?)?,
        );
    }

    #[cfg(feature = "a2a-transport")]
    info!(name: "startup.step", step = 4, stage = "a2a_grpc_listener", "UAR startup progress");
    let _a2a_grpc_listener = if sidecar_mode {
        None
    } else {
        governance_mutation.declare_ingress("a2a-grpc")?;
        let listener = match _a2a_grpc_listener {
            Some(listener) => listener,
            None => {
                let grpc_addr =
                    tokio::net::lookup_host((config.server.host.as_str(), config.server.grpc_port))
                        .await?
                        .next()
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "server.host '{}' did not resolve for A2A gRPC",
                                config.server.host
                            )
                        })?;
                tokio::net::TcpListener::bind(grpc_addr).await?
            }
        };
        let bound_grpc = listener.local_addr()?;
        anyhow::ensure!(
            config.server.orchestrator_a2a_peer.is_none() || bound_grpc.ip().is_loopback(),
            "server.orchestrator_a2a_peer requires loopback A2A gRPC ingress"
        );
        ingress_proofs.push(governance_mutation.register_bound_ingress("a2a-grpc", bound_grpc)?);
        Some(listener)
    };
    startup_checkpoint!("A2A gRPC listener acquisition");
    let governance_admission_tokens =
        governance_mutation.seal_ingress_inventory(&ingress_proofs)?;

    // Initialize Persistence & RAG
    let mut ingest_service: Option<Arc<IngestService>> = None;
    let embedding_config =
        crate::uar::rag::embeddings::EmbeddingConfig::from(&config.llm.embedding);
    let embedding_finalizer: Arc<Mutex<Option<Weak<crate::uar::rag::embeddings::swappable::SwappableEmbeddingBackend>>>> =
        Arc::new(Mutex::new(None));
    let embedding_finalizer_for_close = Arc::clone(&embedding_finalizer);
    let embedding_scope = shutdown_coordinator
        .supervisor
        .register_with_finalizer("local-embedding", "uar-host", async move {
            let failover = {
                embedding_finalizer_for_close
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(Weak::upgrade)
            };
            if let Some(failover) = failover {
                failover
                    .shutdown()
                    .await
                    .map_err(|error| anyhow::anyhow!("local embedding cleanup failed: {error}"))?;
            }
            Ok(())
        })
        .await?;
    startup_checkpoint!("local embedding lifecycle registration");
    // The shared handle is swappable. Opt-in local failover publishes one
    // compatibility-pinned wrapper to every ingestion and query consumer.
    // A failed pair is unavailable rather than silently downgrading to a raw
    // primary without its configured backup or recovery controls.
    let (embedding_failover, embedding_initial_error) = if let Some(failover) = config.llm.embedding.failover.as_ref() {
        match crate::uar::rag::embeddings::failover::LocalEmbeddingFailover::build(
            embedding_config.clone(),
            failover,
            embedding_scope.clone(),
        )
        .await
        {
            Ok(failover) => (Some(failover), None),
            Err(error) => {
                let message = error.to_string();
                warn!(
                    error = %message,
                    "Local embedding failover pair is unavailable; vector retrieval will not start"
                );
                (None, Some(message))
            }
        }
    } else {
        (None, None)
    };
    let mut local_embedding_startup_failure = embedding_initial_error.clone();
    let initial_embedding_backend: Arc<dyn crate::uar::rag::embeddings::EmbeddingBackend> =
        match embedding_failover.as_ref() {
            Some(failover) => Arc::clone(failover)
                as Arc<dyn crate::uar::rag::embeddings::EmbeddingBackend>,
            None if embedding_initial_error.is_some() => Arc::new(
                crate::uar::rag::embeddings::UnavailableEmbeddingBackend::new(
                    embedding_config.vector_dimension,
                    embedding_initial_error
                        .as_deref()
                        .unwrap_or("configured local embedding failover pair is unavailable"),
                ),
            ),
            None if embedding_config.backend == "fastembed" => {
                match crate::uar::rag::embeddings::build_local_backend(
                    &embedding_config,
                    embedding_scope.clone(),
                ) {
                    Ok(backend) => backend,
                    Err(error) => {
                        let message = error.to_string();
                        warn!(
                            backend = %embedding_config.backend,
                            error = %message,
                            "Local embedding backend is unavailable; vector retrieval will not start"
                        );
                        local_embedding_startup_failure = Some(message.clone());
                        Arc::new(crate::uar::rag::embeddings::UnavailableEmbeddingBackend::new(
                            embedding_config.vector_dimension,
                            message,
                        ))
                    }
                }
            }
            None => match crate::uar::rag::embeddings::build_backend(&embedding_config) {
                Ok(backend) => backend,
                Err(error) => {
                    let message = error.to_string();
                    warn!(
                        backend = %embedding_config.backend,
                        error = %message,
                        "Embedding backend is unavailable; chat and agent interfaces will start without vector retrieval"
                    );
                    Arc::new(crate::uar::rag::embeddings::UnavailableEmbeddingBackend::new(
                        embedding_config.vector_dimension,
                        message,
                    ))
                }
            },
        };
    let embedding_backend = Arc::new(
        crate::uar::rag::embeddings::swappable::SwappableEmbeddingBackend::new(
            initial_embedding_backend,
        ),
    );
    *embedding_finalizer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(&embedding_backend));
    if let Some(error) = local_embedding_startup_failure {
        embedding_scope.record_failure(format!(
            "local embedding warmup failed before publication: {error}"
        ));
    } else {
        embedding_scope.mark_ready()?;
    }
    startup_checkpoint!("local embedding lifecycle readiness");
    let vector_matcher = Arc::new(VectorMatcher::new(
        Arc::clone(&embedding_backend),
        config.models.vector_threshold,
    ));

    // Local skill strategies have a separate fixed FastEmbed resource. The
    // configured RAG backend may be hosted and must never acquire a local label.
    let local_skill_finalizer: Arc<Mutex<Option<Weak<crate::uar::rag::embeddings::swappable::SwappableEmbeddingBackend>>>> =
        Arc::new(Mutex::new(None));
    let local_skill_finalizer_for_close = Arc::clone(&local_skill_finalizer);
    let local_skill_scope = shutdown_coordinator.supervisor
        .register_with_finalizer("local-skill-embedding", "uar-host", async move {
            let backend = local_skill_finalizer_for_close.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref().and_then(Weak::upgrade);
            if let Some(backend) = backend {
                backend.shutdown().await
                    .map_err(|error| anyhow::anyhow!("local skill embedding cleanup failed: {error}"))?;
            }
            Ok(())
        }).await?;
    let local_skill_config = crate::uar::rag::embeddings::EmbeddingConfig {
        backend: "fastembed".to_string(),
        model: "bge-small-en-v1.5".to_string(),
        vector_dimension: 384,
        models_dir: config.models.models_dir.clone(),
        strict_models_dir: true,
        ..Default::default()
    };
    let local_skill_matcher = match crate::uar::rag::embeddings::build_local_backend(
        &local_skill_config, local_skill_scope.clone(),
    ) {
        Ok(backend) => {
            let backend = Arc::new(crate::uar::rag::embeddings::swappable::SwappableEmbeddingBackend::new(backend));
            *local_skill_finalizer.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(&backend));
            local_skill_scope.mark_ready()?;
            Some(Arc::new(VectorMatcher::new(backend, config.models.vector_threshold)))
        }
        Err(error) => {
            warn!(%error, "Local skill matching is unavailable; hosted RAG routing is unchanged");
            local_skill_scope.record_failure(format!("local skill embedding assets unavailable: {error}"));
            None
        }
    };
    startup_checkpoint!("local skill embedding resource registration");

    // Embeddings are intentionally lazy. UAR must bind its public interfaces
    // before optional ONNX/model preparation begins; keyword/TF-IDF skill
    // selection and chat do not require an embedding backend at startup.

    // Initialize persistence based on config.
    // All three branches produce trait-object arcs so the types unify across arms.
    let mut persistence_reconnect_transport: Option<Arc<lifecycle_reconnect::ReconnectTransport>>;
    #[cfg(feature = "postgres-backend")]
    let mut live_config_pool = None;
    let (
        persistence_layer,
        compiler_storage,
        collaboration_storage,
        agent_registry,
        mut live_bus,
        credential_store,
        api_key_storage,
        a2ui_design_system_store,
    ): (
        Arc<dyn PersistenceLayer>,
        Option<(
            Arc<dyn crate::uar::compiler::storage::SpecStorage>,
            Arc<dyn crate::uar::compiler::session::persistence::SessionStorage>,
        )>,
        Arc<dyn crate::uar::compiler::collaboration::CollaborationStorage>,
        Option<Arc<dyn crate::uar::api::a2a::AgentRegistry>>,
        Option<Arc<dyn crate::uar::realtime::RealtimeBus>>,
        Option<Arc<dyn uar::security::credentials::CredentialStore>>,
        Arc<dyn uar::security::api_keys::ApiKeyStorage>,
        uar::a2ui::design_systems::store::SharedDesignSystemStore,
    ) = if config.persistence.provider == "memory" {
        #[cfg(feature = "in-memory-backend")]
        {
            persistence_reconnect_transport = None;
            if config.security.is_remote() {
                anyhow::bail!("Remote API-key authority requires durable persistence; memory is a local development mode");
            }
            let persistence_scope = shutdown_coordinator
                .supervisor
                .register("persistence", "uar-host")
                .await?;
            startup_checkpoint!("in-memory persistence registration");
            persistence_scope.mark_ready()?;
            startup_checkpoint!("in-memory persistence readiness");
            (
                Arc::new(InMemoryProvider::new()) as Arc<dyn PersistenceLayer>,
                None,
                Arc::new(crate::uar::compiler::collaboration::InMemoryCollaborationStorage::new())
                    as Arc<dyn crate::uar::compiler::collaboration::CollaborationStorage>,
                None,
                None,
                None,
                Arc::new(InMemoryApiKeyStorage::new()),
                Arc::new(uar::a2ui::design_systems::store::InMemoryDesignSystemStore::new()),
            )
        }
        #[cfg(not(feature = "in-memory-backend"))]
        {
            anyhow::bail!(
                "persistence.provider = 'memory' requires the `in-memory-backend` Cargo feature"
            );
        }
    } else if matches!(
        config.persistence.provider.as_str(),
        "surreal" | "surrealdb"
    ) {
        #[cfg(feature = "surreal-backend")]
        {
            let provider = SurrealDbProvider::new_with_auth(
                &config.persistence.database_url,
                config.persistence.surreal_user.as_deref(),
                config.persistence.surreal_pass.as_deref(),
                config.persistence.surreal_auth_level.as_deref(),
                config.persistence.surreal_ns.as_deref(),
                config.persistence.surreal_db.as_deref(),
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to initialize SurrealDB at '{}': {e}\n\
                Hint: another instance may already be running and holding the database lock.",
                    config.persistence.database_url
                )
            })?;

            let provider = Arc::new(provider);
            let owner = Arc::clone(&provider);
            let store_scope = shutdown_coordinator.supervisor.register_with_finalizer(
                "persistence", "uar-host", async move {
                    let report = owner.close_scope().await;
                    anyhow::ensure!(report.scope_released, "persistence release failed: {:?}", report.failure);
                    Ok(())
                },
            ).await?;
            store_scope.retain_resource_state(Arc::clone(&provider))?;
            startup_checkpoint!("Surreal persistence registration");
            provider.client().query("RETURN 1").await?.check()?;
            startup_checkpoint!("Surreal persistence readiness query");
            store_scope.mark_ready()?;
            startup_checkpoint!("Surreal persistence readiness");
            // Component handles share one lifecycle owner, which closes admission
            // across SDK clones before finalizing the underlying engine.
            let db = provider.client();
            {
                let observed_client = db.clone();
                let reconnect_client = db.clone();
                persistence_reconnect_transport = Some(lifecycle_reconnect::ReconnectTransport::new(
                    move || lifecycle_reconnect::surreal_snapshot(
                        observed_client.transport_generation().map_err(anyhow::Error::from),
                        observed_client.subscribe_transport_state().map_err(anyhow::Error::from)),
                    move |generation| {
                        let client = reconnect_client.clone();
                        async move { client.reconnect(generation).await.map_err(anyhow::Error::from) }
                    },
                ));
            }
            if config.security.is_remote() && provider.catalog_storage_backend() == "memory" {
                anyhow::bail!("Remote API-key authority requires durable SurrealDB; memory is a local development mode");
            }
            let api_key_storage = Arc::new(uar::security::api_keys::SurrealApiKeyStorage::new(db.clone())
                .with_request_timeout_ms(config.resilience.request_timeout_ms))
                as Arc<dyn uar::security::api_keys::ApiKeyStorage>;
            let a2ui_store = Arc::new(
                uar::a2ui::design_systems::store::SurrealDesignSystemStore::new(db.clone()),
            )
                as uar::a2ui::design_systems::store::SharedDesignSystemStore;
            let compiler_store = Arc::new(
                crate::uar::compiler::storage::surreal::SurrealCompilerStorage::new(db.clone()),
            );
            let collaboration_store = Arc::new(
                crate::uar::compiler::collaboration::SurrealCollaborationStorage::new(
                    db.clone(),
                    provider.catalog_storage_backend(),
                ),
            )
                as Arc<dyn crate::uar::compiler::collaboration::CollaborationStorage>;
            let spec: Arc<dyn crate::uar::compiler::storage::SpecStorage> =
                Arc::clone(&compiler_store) as Arc<dyn crate::uar::compiler::storage::SpecStorage>;
            let sess: Arc<dyn crate::uar::compiler::session::persistence::SessionStorage> =
                compiler_store
                    as Arc<dyn crate::uar::compiler::session::persistence::SessionStorage>;
            let registry = Arc::new(crate::uar::api::a2a::SurrealAgentRegistry::new(db.clone()))
                as Arc<dyn crate::uar::api::a2a::AgentRegistry>;

            // Durable per-user credential store on the same DB connection.
            let credential_store = Some(Arc::new(
                uar::security::credentials::SurrealCredentialStore::new(db.clone()),
            )
                as Arc<dyn uar::security::credentials::CredentialStore>);

            // Keep the published embedded diagnostics stream, owning exact
            // subscriptions rather than sweeping registrations by table.
            let surreal_live_bus = Arc::new(crate::uar::realtime::surreal_bus::LiveQueryBus::start(
                db,
                false,
            ));
            let live_bus =
                Some(Arc::clone(&surreal_live_bus) as Arc<dyn crate::uar::realtime::RealtimeBus>);

            (
                provider as Arc<dyn PersistenceLayer>,
                Some((spec, sess)),
                collaboration_store,
                Some(registry),
                live_bus,
                credential_store,
                api_key_storage,
                a2ui_store,
            )
        }
        #[cfg(not(feature = "surreal-backend"))]
        {
            anyhow::bail!(
                "persistence.provider = '{}' requires the `surreal-backend` Cargo feature",
                config.persistence.provider
            );
        }
    } else {
        // Non-surreal persistence requested. Only available when the
        // `postgres-backend` Cargo feature is enabled at build time.
        #[cfg(feature = "postgres-backend")]
        {
            persistence_reconnect_transport = None;
            let provider = PostgresProvider::new(&config.persistence.database_url).await?;
            let pool = provider.get_pool().clone();
            live_config_pool = Some(pool.clone());
            let owned_pool = pool.clone();
            let store_scope = shutdown_coordinator.supervisor.register_with_finalizer(
                "persistence", "uar-host", async move { owned_pool.close().await; Ok(()) },
            ).await?;
            store_scope.retain_resource_state(Arc::new(pool.clone()))?;
            startup_checkpoint!("PostgreSQL persistence registration");
            sqlx::query("SELECT 1").execute(&pool).await?;
            startup_checkpoint!("PostgreSQL persistence readiness query");
            store_scope.mark_ready()?;
            startup_checkpoint!("PostgreSQL persistence readiness");
            let api_key_storage = Arc::new(uar::security::api_keys::PostgresApiKeyStorage::new(pool.clone())
                .with_request_timeout_ms(config.resilience.request_timeout_ms))
                as Arc<dyn uar::security::api_keys::ApiKeyStorage>;
            let a2ui_store = Arc::new(
                uar::a2ui::design_systems::store::PostgresDesignSystemStore::new(pool.clone()),
            )
                as uar::a2ui::design_systems::store::SharedDesignSystemStore;

            // Start the Postgres LISTEN/NOTIFY realtime bus on the same pool.
            let live_bus = Some(Arc::new(
                crate::uar::realtime::postgres_bus::PostgresNotifyBus::start(pool.clone()),
            ) as Arc<dyn crate::uar::realtime::RealtimeBus>);

            let compiler_store = Arc::new(
                crate::uar::compiler::storage::postgres::PostgresCompilerStorage::new(pool.clone()),
            );
            let collaboration_store = Arc::new(
                crate::uar::compiler::collaboration::PostgresCollaborationStorage::new(
                    pool.clone(),
                ),
            )
                as Arc<dyn crate::uar::compiler::collaboration::CollaborationStorage>;
            let spec: Arc<dyn crate::uar::compiler::storage::SpecStorage> =
                Arc::clone(&compiler_store) as Arc<dyn crate::uar::compiler::storage::SpecStorage>;
            let sess: Arc<dyn crate::uar::compiler::session::persistence::SessionStorage> =
                compiler_store
                    as Arc<dyn crate::uar::compiler::session::persistence::SessionStorage>;
            let registry = Arc::new(crate::uar::api::a2a::PostgresAgentRegistry::new(
                pool.clone(),
            )) as Arc<dyn crate::uar::api::a2a::AgentRegistry>;

            // Durable per-user credential store on the same pool (CH-02) — no
            // longer falls back to in-memory on Postgres.
            let credential_store = Some(Arc::new(
                uar::security::credentials::PostgresCredentialStore::new(pool),
            )
                as Arc<dyn uar::security::credentials::CredentialStore>);

            (
                Arc::new(provider) as Arc<dyn PersistenceLayer>,
                Some((spec, sess)),
                collaboration_store,
                Some(registry),
                live_bus,
                credential_store,
                api_key_storage,
                a2ui_store,
            )
        }
        #[cfg(not(feature = "postgres-backend"))]
        {
            anyhow::bail!(
                "persistence.provider = '{}' requires the `postgres-backend` Cargo \
                 feature to be enabled at build time. This build of UAR was compiled \
                 with embedded SurrealDB only — set persistence.provider = \"surreal\" \
                 in your config or rebuild with --features postgres-backend.",
                config.persistence.provider
            );
        }
    };
    let persistence_scope = shutdown_coordinator.supervisor.register("persistence-access", "uar-host").await?;
    persistence_scope.declare_dependencies(["persistence"])?;
    startup_checkpoint!("persistence access registration");
    let persistence_layer: Arc<dyn PersistenceLayer> = Arc::new(
        uar::persistence::scoped::ScopedPersistence::new(persistence_layer, persistence_scope.clone()));
    persistence_scope.mark_ready()?;
    startup_checkpoint!("persistence access readiness");
    let persistence = Some(Arc::clone(&persistence_layer));
    let team_execution_available = persistence_layer.supports_durable_agent_instances()
        || (matches!(config.persistence.provider.as_str(), "surreal" | "surrealdb")
            && ["ws://", "wss://", "http://", "https://"]
                .iter()
                .any(|scheme| config.persistence.database_url.starts_with(scheme)));
    if let Some(bus) = live_bus.as_ref().and_then(|bus| bus.lifecycle()) {
        let owner = Arc::clone(&bus);
        let scope = shutdown_coordinator.supervisor.register_with_finalizer(
            "realtime", "uar-host", async move { owner.shutdown().await },
        ).await?;
        startup_checkpoint!("realtime lifecycle registration");
        shutdown_coordinator.control.register_bus("realtime", Arc::clone(&bus));
        let reconnect_pair = lifecycle_reconnect::ReconnectPair::new(persistence_reconnect_transport.clone(), Arc::clone(&bus));
        if let Some(transport) = persistence_reconnect_transport.take() {
            shutdown_coordinator.control.register_transport("persistence", Arc::clone(&transport));
            let pair = Arc::clone(&reconnect_pair);
            shutdown_coordinator.supervisor.register_reconnect("persistence", move |generation| {
                let pair = Arc::clone(&pair);
                async move { pair.reconnect(true, generation).await }
            }).await?;
            if !shutdown_coordinator.host_owns_reconnect {
                lifecycle_auto_reconnect::start(&shutdown_coordinator.supervisor, "persistence",
                    ["persistence", "realtime"], transport).await?;
                startup_checkpoint!("persistence auto-reconnect registration");
            }
        }
        shutdown_coordinator.supervisor.register_reconnect("realtime", move |generation| {
            let pair = Arc::clone(&reconnect_pair);
            async move { pair.reconnect(false, generation).await }
        }).await?;
        startup_checkpoint!("realtime reconnect registration");
        bus.ready().await?;
        startup_checkpoint!("realtime readiness");
        scope.mark_ready()?;
        startup_checkpoint!("realtime lifecycle readiness");
    }

    let mut implemented_capabilities = uar::api::capabilities::IMPLEMENTED_CAPABILITIES.to_vec();
    if sidecar_mode {
        implemented_capabilities.push(uar::security::delegation_grants::DELEGATION_GRANTS_CAPABILITY);
    }
    if persistence_layer.supports_durable_agent_instances() {
        implemented_capabilities.push("durable_agent_instances_v1");
    }
    if persistence_layer.supports_durable_observers() {
        implemented_capabilities.push("local_scoped_observers_v1");
    }
    if team_execution_available {
        implemented_capabilities.push("collaboration_team_execution_v1");
        if uar::api::capabilities::workflow_execution_enabled() { implemented_capabilities.push(uar::domain::workflow_execution::WORKFLOW_CAPABILITY); }
        if uar::api::capabilities::team_execution_b_enabled(){implemented_capabilities.extend(uar::api::capabilities::TEAM_EXECUTION_B_CAPABILITIES); }
    }
    let service_instance = Arc::new(uar::service_instance::ServiceInstanceAuthority::new(
        &config.service_instance,
        &config.a2a.instance_id,
        &bound_origin,
        sidecar_mode,
        &implemented_capabilities,
    ));
    let mut effective_a2a_config = config.a2a.clone();
    effective_a2a_config.instance_id = service_instance.descriptor().instance.id.clone();

    // Settings manager, provider registry seed, and credential services initialize
    // BEFORE ingest/memory construction so those services are built from the
    // effective (persisted) configuration, not the boot snapshot (ADR-010).
    let mut hydrate_mcp_from_settings = false;

    // Initialize Provider Registry
    let provider_registry = Arc::new(crate::llm::ProviderRegistry::new());
    info!(name: "startup.step", step = 7, stage = "provider_registry_seed", "UAR startup progress");
    provider_registry.set_llm_defaults(&llm_config).await;
    provider_registry.seed_from_llm_config(&llm_config).await;
    if !config.providers.is_empty() {
        provider_registry
            .seed_from_configs(config.providers.clone())
            .await;
    }
    startup_checkpoint!("provider registry initialization");

    // Credential source authority is independent of encrypted-service availability.
    let credential_policy = Arc::new(
        uar::security::credentials::CredentialTenancyPolicy::from_config(
            config.security.provider_credentials.clone(),
        ).map_err(|_| anyhow::anyhow!("Provider credential policy configuration is invalid"))?,
    );
    let provider_service: Option<Arc<uar::security::credentials::ProviderService>> = {
        let store: Arc<dyn uar::security::credentials::CredentialStore> =
            credential_store.clone().unwrap_or_else(|| {
                Arc::new(uar::security::credentials::InMemoryCredentialStore::new())
            });
        match uar::security::credentials::ProviderService::from_env(store) {
            Ok(Some(svc)) => {
                tracing::info!("Multi-tenant provider credentials enabled");
                Some(Arc::new(svc.with_policy(Arc::clone(&credential_policy))
                    .map_err(|_| anyhow::anyhow!("Provider credential policy configuration is invalid"))?
                    .with_store_timeout(std::time::Duration::from_millis(config.resilience.admission_timeout_ms))))
            }
            Ok(None) => None,
            Err(_) => {
                anyhow::bail!("Provider credential encryption or owner mapping configuration is invalid");
            }
        }
    };

    if let Some(service) = provider_service.as_ref() {
        let service = Arc::clone(service);
        shutdown_coordinator.supervisor.register_with_finalizer("credential-migrations", "uar-host", async move {
            let report = service.shutdown_migrations().await;
            anyhow::ensure!(report.unresolved_operation_ids.is_empty(),
                "credential migration outcomes unresolved: {:?}", report.unresolved_operation_ids);
            Ok(())
        }).await?;
        startup_checkpoint!("credential migration lifecycle registration");
    }

    // Resolve the durable governance preference only after the bound ingress
    // inventory is sealed, and before RunManager or any serve loop is exposed.
    let settings_manager: Option<Arc<crate::uar::settings::manager::SettingsManager>> =
        if let Some(p) = &persistence {
            let mgr = crate::uar::settings::manager::SettingsManager::new(Arc::clone(p))
                .with_governance_runtime(governance_mutation.clone(), governance_status.clone())
                .with_realtime_bus(live_bus.clone());
            let mgr = Arc::new(if sidecar_mode {
                mgr.with_sidecar_feature_locks()
            } else {
                mgr
            });
            let governance_bootstrap = async {
                let persisted = mgr
                    .load_optional_persisted_value("governance.enabled")
                    .await?
                    .map(|value| {
                        value.as_bool().ok_or_else(|| {
                            anyhow::anyhow!("persisted governance.enabled is not a boolean")
                        })
                    })
                    .transpose()?;
                let plan = governance_mutation.preference_plan(persisted)?;
                mgr.apply_governance_preference_plan(&plan).await?;
                let stats = mgr
                    .initialize_with_governance_default(&config, plan.target_enabled)
                    .await?;
                governance_mutation.finalize_preference(&plan)?;
                Ok::<_, anyhow::Error>(stats)
            }
            .await;

            match governance_bootstrap {
                Ok(stats) => {
                    info!(
                        seeded = stats.seeded,
                        updated = stats.updated,
                        drift = stats.drift_count,
                        types = stats.types_upserted,
                        "Settings bootstrapped from config into DB"
                    );
                    if let Err(e) = mgr
                        .seed_providers_from_registry(
                            provider_registry.as_ref(),
                            provider_service.is_none(),
                        )
                        .await
                    {
                        tracing::error!(error = ?e, "Failed to seed configured providers into the settings DB");
                    }
                    if let Some(service) = provider_service.as_ref()
                        && let Err(e) = mgr
                            .protect_provider_credentials(
                                provider_registry.as_ref(),
                                service.as_ref(),
                            )
                            .await
                    {
                        tracing::error!(error = ?e, "Failed to protect provider credentials");
                    }
                    if let Err(e) = crate::uar::settings::hydrate_provider_registry_from_settings(
                        provider_registry.as_ref(),
                        mgr.as_ref(),
                    )
                    .await
                    {
                        tracing::error!(error = ?e, "Failed to hydrate provider registry from settings database");
                    }
                    hydrate_mcp_from_settings = true;

                    // ADR-010 §1a (c). Audited HERE, after hydration, because
                    // this is the first moment the registry reflects the
                    // settings database -- the authoritative source. Auditing
                    // the config file instead is what let an enabled `openai`
                    // at api.openai.com sit in a "local-only" deployment while
                    // a config-file test stayed green.
                    if crate::llm::local_only::enabled() {
                        let resolved = provider_registry.list().await;
                        let rows: Vec<(&str, &str, bool)> = resolved
                            .iter()
                            .map(|p| (p.id.as_str(), p.base_url.as_str(), p.enabled))
                            .collect();
                        let offenders = crate::llm::local_only::audit_providers(rows);
                        if offenders.is_empty() {
                            info!(
                                providers = resolved.len(),
                                "local-only inference verified: every enabled provider is loopback"
                            );
                        } else {
                            for o in &offenders {
                                tracing::error!(
                                    provider = %o.id,
                                    base_url = %o.base_url,
                                    "local-only inference is on but this enabled provider is not loopback"
                                );
                            }
                            anyhow::bail!(
                                "{} is set but {} enabled provider(s) are not loopback: {}. \
                                 Refusing to start: a run could send the user's code context \
                                 off this machine.",
                                crate::llm::local_only::ENV_LOCAL_ONLY,
                                offenders.len(),
                                offenders
                                    .iter()
                                    .map(|o| format!("{} -> {}", o.id, o.base_url))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            );
                        }
                    }
                }
                Err(error) => {
                    finalize_failed_governance_bootstrap(&governance_mutation, &error)?;
                }
            }
            Some(mgr)
        } else {
            governance_mutation.finalize_mutation_unavailable()?;
            info!("No persistence layer — settings manager disabled");
            None
        };
    startup_checkpoint!("settings and governance initialization");

    // Apply persisted `llm.embedding.*` over the boot embedding config. The
    // settings DB is authoritative after first boot (ADR-010); the shared
    // swappable handle repoints every consumer atomically. An overlay that
    // fails to build keeps the config-built backend and is logged — the same
    // degradation contract as initial backend construction.
    if embedding_failover.is_none() && let Some(mgr) = settings_manager.as_ref() {
        let persisted_backend = mgr
            .get_typed::<String>("llm.embedding.backend")
            .await
            .ok()
            .flatten();
        let persisted_model = mgr
            .get_typed::<String>("llm.embedding.model")
            .await
            .ok()
            .flatten();
        let persisted_dimension = mgr
            .get_typed::<usize>("llm.embedding.vector_dimension")
            .await?;
        let persisted_send_dimensions = mgr.get_typed::<bool>("llm.embedding.send_dimensions").await?;
        let mut effective = embedding_config.clone();
        if let Some(b) = persisted_backend
            && !b.trim().is_empty()
        {
            effective.backend = b;
        }
        if let Some(m) = persisted_model
            && !m.trim().is_empty()
        {
            effective.model = m;
        }
        if let Some(dimension) = persisted_dimension {
            anyhow::ensure!((1..=16_000).contains(&dimension),
                "persisted embedding vector dimension is invalid");
            effective.vector_dimension = dimension;
        }
        if let Some(send_dimensions) = persisted_send_dimensions {
            effective.send_dimensions = send_dimensions;
        }
        if effective.backend != embedding_config.backend
            || effective.model != embedding_config.model
            || effective.vector_dimension != embedding_config.vector_dimension
            || effective.send_dimensions != embedding_config.send_dimensions
        {
            let rebuilt = if effective.backend == "fastembed" {
                crate::uar::rag::embeddings::build_local_backend(
                    &effective,
                    embedding_scope.clone(),
                )
            } else {
                crate::uar::rag::embeddings::build_backend(&effective)
            };
            match rebuilt {
                Ok(backend)
                    if backend.backend_name() == effective.backend
                        && backend.model_id() == effective.model
                        && backend.vector_dimension() == effective.vector_dimension =>
                {
                    let (name, model, dimension) = (
                        backend.backend_name().to_string(),
                        backend.model_id().to_string(),
                        backend.vector_dimension(),
                    );
                    let provenance = backend.provenance();
                    embedding_backend.swap(backend);
                    info!(
                        backend = %name,
                        model = %model,
                        dimension,
                        provenance_source = provenance.as_ref().map(|p| p.source_dir.as_str()),
                        provenance_manifest = provenance
                            .as_ref()
                            .map(|p| p.asset_manifest_sha256.as_str()),
                        "Embedding backend applied from persisted llm.embedding settings"
                    );
                }
                Ok(backend) => {
                    // The rows request a value this build canonicalizes away
                    // (e.g. fastembed ignores `model` and always serves the
                    // packaged bge-small). REST rejects such mutations; rows
                    // like this can only predate the contract or be written
                    // out-of-band — keep the config-built backend and say so.
                    warn!(
                        backend = %effective.backend,
                        model = %effective.model,
                        served_model = %backend.model_id(),
                        "Persisted embedding settings are not honored by this build; keeping config-built backend"
                    );
                }
                Err(error) => {
                    warn!(
                        backend = %effective.backend,
                        model = %effective.model,
                        error = %error,
                        "Persisted embedding settings failed to build; keeping config-built backend"
                    );
                }
            }
        }
    }

    if embedding_failover.is_some() {
        info!(
            "Persisted llm.embedding backend/model overlay is disabled while local failover owns the compatible pair"
        );
    }

    // Truthful instance status at boot: which asset directory is serving and
    // its manifest digest, regardless of whether an overlay was applied.
    if let Some(p) = embedding_backend.provenance() {
        info!(
            source_dir = %p.source_dir,
            asset_manifest = %p.asset_manifest_sha256,
            "Serving embedding instance provenance"
        );
    }

    // The ingest strategy comes from effective `rag.chunking_*` settings so a
    // persisted mutation applies after restart. Live re-chunking of queued
    // jobs is not supported; mutations report restart-required activation.
    let ingest_strategy = match settings_manager.as_ref() {
        Some(mgr) => {
            let strategy_name = mgr
                .get_typed::<String>("rag.chunking_strategy")
                .await
                .ok()
                .flatten();
            let chunk_size = mgr
                .get_typed::<u64>("rag.chunk_size")
                .await
                .ok()
                .flatten()
                .map(|v| v as usize);
            let semantic_threshold = mgr
                .get_typed::<f32>("rag.semantic_threshold")
                .await
                .ok()
                .flatten();
            match (strategy_name.as_deref(), chunk_size, semantic_threshold) {
                (Some(name), size, threshold) => {
                    let mut strategy = uar::api::knowledge::parse_chunk_strategy(Some(name), size);
                    if let (uar::rag::chunking::ChunkingStrategy::Semantic { .. }, Some(t)) =
                        (&mut strategy, threshold)
                    {
                        strategy = uar::rag::chunking::ChunkingStrategy::Semantic { threshold: t };
                    }
                    strategy
                }
                (None, _, _) => ChunkingStrategy::Semantic { threshold: 0.5 },
            }
        }
        None => ChunkingStrategy::Semantic { threshold: 0.5 },
    };
    startup_checkpoint!("effective ingestion configuration");

    // Initialize Ingest Service if persistence is available
    if let Some(p) = &persistence {
        let ingest = Arc::new(IngestService::new(
            Arc::clone(p),
            Arc::clone(&embedding_backend),
            ingest_strategy,
        ));
        ingest_service = Some(Arc::clone(&ingest));

        // The subscribed initial snapshot may start ingestion immediately.
        // Resolve its destination before starting that producer.
        if let Err(e) = ensure_default_knowledge_base(&**p, None).await {
            tracing::error!("Failed to ensure default KB: {:?}", e);
        } else {
            info!("Default knowledge base ensured.");
        }

        // Resolve filesystem failures before admitting the watcher producer, so
        // startup reports the configured path and original I/O cause.
        let ingest_dir = config.server.ingest_directory.clone();
        tokio::fs::create_dir_all(&ingest_dir).await.map_err(|error| anyhow::anyhow!(
            "Failed to create ingestion directory '{}': {error}", ingest_dir.display()
        ))?;
        startup_checkpoint!("ingestion directory preparation");

        // The host owns the watcher until its cancellation is acknowledged.
        let ingest_svc_clone = Arc::clone(&ingest);
        let watcher_scope = shutdown_coordinator.supervisor.register("ingestion-files", "uar-host").await?;
        startup_checkpoint!("ingestion file watcher registration");
        let watcher_stop = watcher_scope.cancellation_token();
        let (watcher_ready, watcher_readiness) = tokio::sync::oneshot::channel();
        watcher_scope.spawn("filesystem-events", async move {
            ingest_svc_clone.watch_with_readiness(ingest_dir, "default".to_string(),
                watcher_stop, Some(watcher_ready)).await?;
            Ok(())
        })?;
        startup_checkpoint!("ingestion file watcher admission");
        watcher_readiness.await
            .map_err(|_| anyhow::anyhow!("ingestion watcher ended before native registration acknowledgment"))?
            .map_err(anyhow::Error::msg)?;
        watcher_scope.mark_ready()?;
        startup_checkpoint!("ingestion file watcher readiness");

        // Seed built-in agents so they are persisted, realtime-backed entities.
        // Existing persisted definitions retain operator settings. Failure to
        // establish the required built-ins must not publish false readiness;
        // the startup owner joins registered resources on this error path.
        seed_builtin_agents(&**p).await
            .map_err(|error| anyhow::anyhow!("Failed to seed built-in agents: {error}"))?;

        if !p.supports_durable_accounting() {
            match p.list_agents().await {
                Ok(agents) => {
                    let bounded_agent_count = agents.iter().filter(|agent| {
                        uar::runtime::thread::policy_intersection::ThreadBudgets::from_artifact(agent)
                            .is_ok_and(|limits| limits.max_tokens_per_turn.is_some()
                                || limits.max_tokens_per_session.is_some()
                                || limits.max_cost_per_session_usd.is_some())
                    }).count();
                    if bounded_agent_count > 0 {
                        tracing::warn!(
                            category = "budget_durable_storage_unavailable",
                            eligibility = p.durable_store_eligibility().as_str(),
                            bounded_agent_count,
                            "Persisted agent budgets require durable accounting; bounded runs will be refused before provider contact"
                        );
                    }
                }
                Err(_) => tracing::warn!(
                    category = "budget_preflight_inventory_unavailable",
                    "Startup could not inspect persisted agent budgets; run admission remains authoritative"
                ),
            }
        }

        info!("Persistence and RAG enabled.");
    }
    startup_checkpoint!("persistence-backed RAG initialization");

    // Initialise the memory system from the EFFECTIVE memory configuration:
    // persisted `memory.*` settings rows overlay the boot config (ADR-010 —
    // the settings DB is authoritative after first boot). Live reconfiguration
    // of the memory service is not supported; REST mutations of `memory.*`
    // persist and are reported as restart-required.
    let mut effective_memory = config.memory.clone();
    if let Some(mgr) = settings_manager.as_ref() {
        if let Ok(Some(v)) = mgr.get_typed::<bool>("memory.enabled").await {
            effective_memory.enabled = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<String>("memory.db_path").await
            && !v.trim().is_empty()
        {
            effective_memory.db_path = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<String>("memory.embedding_provider").await
            && !v.trim().is_empty()
        {
            effective_memory.embedding_provider = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<String>("memory.embedding_model").await
            && !v.trim().is_empty()
        {
            effective_memory.embedding_model = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<bool>("memory.auto_capture").await {
            effective_memory.auto_capture = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<bool>("memory.inject_context").await {
            effective_memory.inject_context = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<Option<f32>>("memory.injection_min_similarity").await {
            effective_memory.injection_min_similarity = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<u32>("memory.max_context_tokens").await {
            effective_memory.max_context_tokens = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<f32>("memory.vector_weight").await {
            effective_memory.vector_weight = v;
        }
        if let Ok(Some(v)) = mgr.get_typed::<f32>("memory.bm25_weight").await {
            effective_memory.bm25_weight = v;
        }
    }
    #[cfg(feature = "surreal-backend")]
    if effective_memory.enabled && matches!(config.persistence.provider.as_str(), "surreal" | "surrealdb")
    {
        use uar::persistence::providers::surreal::SurrealEndpoint;
        let persistence_path = SurrealEndpoint::parse(&config.persistence.database_url).path_identity();
        let memory_endpoint = effective_memory.surreal_endpoint.clone()
            .unwrap_or_else(|| format!("surrealkv://{}", effective_memory.db_path));
        let memory_path = SurrealEndpoint::parse(&memory_endpoint).path_identity();
        anyhow::ensure!(persistence_path.is_none() || persistence_path != memory_path,
            "persistence and memory cannot independently own the same embedded directory");
    }
    let memory_service: Option<Arc<MemoryService>> = if effective_memory.enabled {
        match MemoryService::new(effective_memory.clone()).await {
            Ok(svc) => {
                info!(
                    "MemoryService initialized (embedding_api={}, embedding_model={}, auto_capture={}, inject_context={})",
                    effective_memory.resolved_embedding_api(),
                    effective_memory.embedding_model,
                    effective_memory.auto_capture,
                    effective_memory.inject_context
                );
                Some(Arc::new(svc))
            }
            Err(e) => return Err(e.context("configured memory service initialization failed")),
        }
    } else {
        info!("Memory system disabled (UAR_MEMORY__ENABLED not set)");
        None
    };

    if let Some(memory) = memory_service.as_ref() {
        let memory = Arc::clone(memory);
        let retained_memory = Arc::clone(&memory);
        let scope = shutdown_coordinator.supervisor.register_with_finalizer("memory", "uar-host", async move {
            let report = memory.close_scope().await;
            anyhow::ensure!(report.scope_released && report.failure.is_none()
                && (!matches!(report.ownership, uar::memory::service::MemoryStorageOwnership::UarOwned)
                    || report.engine_close_acknowledged), "memory closure failed: {:?}", report.failure);
            Ok(())
        }).await?;
        scope.retain_resource_state(retained_memory)?;
        startup_checkpoint!("memory lifecycle registration");
        scope.mark_ready()?;
        startup_checkpoint!("memory lifecycle readiness");
    }

    #[cfg(feature = "surreal-backend")]
    if let Some(memory) = memory_service.as_ref() {
        let bus = Arc::new(uar::realtime::surreal_bus::LiveQueryBus::start_memory(memory.subscription_client()?));
        let owner = Arc::clone(&bus);
        let scope = shutdown_coordinator.supervisor.register_with_finalizer("memory-realtime", "uar-host",
            async move { owner.shutdown().await }).await?;
        scope.declare_dependencies(["memory"])?;
        startup_checkpoint!("memory realtime lifecycle registration");
        let lifecycle = uar::realtime::RealtimeBus::lifecycle(bus.as_ref())
            .ok_or_else(|| anyhow::anyhow!("memory subscription lifecycle missing"))?;
        shutdown_coordinator.control.register_bus("memory-realtime", Arc::clone(&lifecycle));
        let observed_client = memory.subscription_client()?;
        let observed_transport = observed_client.subscribe_transport_state()?;
        let reconnect_memory = Arc::clone(memory);
        let memory_transport = lifecycle_reconnect::ReconnectTransport::new(
            move || lifecycle_reconnect::surreal_snapshot(observed_client.transport_generation(), Ok(observed_transport.clone())),
            move |generation| {
                let memory = Arc::clone(&reconnect_memory);
                async move { memory.reconnect(generation).await }
            },
        );
        shutdown_coordinator.control.register_transport("memory", Arc::clone(&memory_transport));
        let reconnect_pair = lifecycle_reconnect::ReconnectPair::new(Some(Arc::clone(&memory_transport)), Arc::clone(&lifecycle));
        let subscription_reconnect = Arc::clone(&reconnect_pair);
        shutdown_coordinator.supervisor.register_reconnect("memory-realtime", move |generation| {
            let pair = Arc::clone(&subscription_reconnect);
            async move { pair.reconnect(false, generation).await }
        }).await?;
        startup_checkpoint!("memory realtime reconnect registration");
        bus.ready().await?;
        startup_checkpoint!("memory realtime readiness");
        scope.mark_ready()?;
        startup_checkpoint!("memory realtime lifecycle readiness");
        live_bus = Some(Arc::new(uar::realtime::CompositeRealtimeBus { primary: live_bus, memory: bus }));
        let memory = Arc::clone(memory);
        shutdown_coordinator.supervisor.register_reconnect("memory", move |generation| {
            let pair = Arc::clone(&reconnect_pair);
            async move { pair.reconnect(true, generation).await }
        }).await?;
        startup_checkpoint!("memory reconnect registration");
        if !shutdown_coordinator.host_owns_reconnect {
            lifecycle_auto_reconnect::start(&shutdown_coordinator.supervisor, "memory",
                ["memory", "memory-realtime"], memory_transport).await?;
            startup_checkpoint!("memory auto-reconnect registration");
        }
        let ttl_scope = shutdown_coordinator.supervisor.register("memory-expiry", "uar-host").await?;
        ttl_scope.declare_dependencies(["memory", "memory-realtime"])?;
        startup_checkpoint!("memory expiry worker registration");
        let stop = ttl_scope.cancellation_token();
        let expiry_memory = Arc::clone(&memory);
        ttl_scope.spawn("memory-expiry-due", async move {
            let (shutdown, receiver) = tokio::sync::watch::channel(false);
            let worker = uar::memory::background::run_ttl_worker(expiry_memory, receiver, 0);
            tokio::pin!(worker);
            tokio::select! {
                () = &mut worker => {}
                () = stop.cancelled() => {
                    shutdown.send_replace(true);
                    worker.await;
                }
            }
            Ok(())
        })?;
        if let Some(mut changes) = live_bus.as_ref().and_then(|bus| bus.subscribe(uar::realtime::EntityTopic::Memory)) {
            let stop = ttl_scope.cancellation_token();
            ttl_scope.spawn("memory-committed-expiry", async move {
                loop {
                    tokio::select! {
                        () = stop.cancelled() => return Ok(()),
                        change = changes.recv() => match change {
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => memory.notify_committed_memory_change(),
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => anyhow::bail!("memory committed-change source ended"),
                        }
                    }
                }
            })?;
        }
        ttl_scope.mark_ready()?;
        startup_checkpoint!("memory expiry worker readiness");
    }

    // MCP: connect once at startup
    // We update this to include native tools if persistence is present
    let mcp_config_path = mcp_config_path
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new("mcp.json"));
    let mut mcp_registry = if sidecar_mode || !config.server.mcp_shared_transports_enabled {
        // A sidecar never opens shared global transports. It does retain the
        // administrator-owned definitions so a trusted host can select an
        // exact registered destination and attach a run-owned credential.
        match McpRegistry::catalog_from_file(mcp_config_path.to_string_lossy().as_ref()) {
            Ok(registry) => {
                info!(
                    path = %mcp_config_path.display(),
                    "Sidecar mode — loaded MCP destination catalog without connecting"
                );
                registry
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                info!(
                    path = %mcp_config_path.display(),
                    "Sidecar mode — no MCP destination catalog configured"
                );
                McpRegistry::empty()
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %mcp_config_path.display(),
                    "Sidecar MCP destination catalog is invalid; remote grants are unavailable"
                );
                McpRegistry::empty()
            }
        }
    } else {
        match McpRegistry::configured_catalog_from_file(mcp_config_path.to_string_lossy().as_ref()) {
            Ok(registry) => registry,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %mcp_config_path.display(),
                    "Could not load MCP config — starting with empty MCP registry. \
                     Tools from the configured file will not be available until it is created."
                );
                McpRegistry::configured_empty()
            }
        }
    };

    // Register memory tools — live service if enabled, no-op shims otherwise.
    let save_tool = Arc::new(crate::uar::tools::memory::MemorySaveTool::new(
        memory_service.clone(),
    ));
    let recall_tool = Arc::new(crate::uar::tools::memory::MemoryRecallTool::new(
        memory_service.clone(),
    ));
    let list_tool = Arc::new(crate::uar::tools::memory::MemoryListTool::new(
        memory_service.clone(),
    ));
    let delete_tool = Arc::new(crate::uar::tools::memory::MemoryDeleteTool::new(
        memory_service.clone(),
    ));
    let update_tool = Arc::new(crate::uar::tools::memory::MemoryUpdateTool::new(
        memory_service.clone(),
    ));
    let history_tool = Arc::new(crate::uar::tools::memory::MemoryHistoryTool::new(
        memory_service.clone(),
    ));
    let policy_tool = Arc::new(crate::uar::tools::memory::MemoryPolicyTool::new(
        memory_service.clone(),
    ));
    mcp_registry = mcp_registry
        .with_native_tool(save_tool)?
        .with_native_tool(recall_tool)?
        .with_native_tool(list_tool)?
        .with_native_tool(delete_tool)?
        .with_native_tool(update_tool)?
        .with_native_tool(history_tool)?
        .with_native_tool(policy_tool)?;
    info!(
        "Native tools (memory_save, memory_recall, memory_list, memory_delete_by_id, memory_update_by_id, memory_history) registered — active={}",
        memory_service.is_some()
    );

    let mcp = Arc::new(mcp_registry);
    let mcp_owner = Arc::clone(&mcp);
    shutdown_coordinator.supervisor.register_with_finalizer("mcp", "uar-host", async move {
        mcp_owner.shutdown_report().await
    }).await?;
    startup_checkpoint!("MCP lifecycle registration");
    if hydrate_mcp_from_settings
        && let Some(mgr) = settings_manager.as_ref()
    {
        crate::uar::api::mcp_admin::hydrate_registry(&mcp, mgr)
            .await
            .map_err(|error| anyhow::anyhow!("Failed to establish effective MCP destination policy: {error:#}"))?;
        startup_checkpoint!("persisted MCP policy hydration");
    }
    let mcp_environment = Arc::new(crate::mcp::binding_cache::McpBindingEnvironment::new(
        std::env::current_dir()?,
        std::env::vars_os().collect(),
    )?);
    let projected_mcp_runtime = crate::mcp::runtime::McpRuntimeManager::new(
        crate::mcp::binding_cache::McpBindingCache::default(),
        Arc::new(crate::mcp::runtime::ConfiguredMcpConnector::with_registry(Arc::clone(&mcp))),
        Duration::from_secs(30),
        Duration::from_secs(30),
    )?;
    startup_checkpoint!("projected MCP runtime construction");

    let projected_owner = projected_mcp_runtime.clone();
    shutdown_coordinator.supervisor.register_with_finalizer("projected-mcp", "uar-host",
        async move { projected_owner.shutdown().await }).await?;
    startup_checkpoint!("projected MCP lifecycle registration");

    for (name, _tool) in mcp.tools() {
        info!(name: "mcp.tool.discovered", tool = %name, "MCP tool discovered");
    }

    // Capture the registry now; register after persisted preferences load.
    let native_skill_registry = Arc::new(NativeSkillRegistry::new());

    // Correction clients are authorized for the requesting principal when used.
    // Retain this optional state field for callers of AppState; startup never
    // captures an unscoped correction client from a house credential.
    #[cfg(feature = "response-quality")]
    let orchestrator: Option<Arc<Orchestrator>> = None;

    // Session store
    let sessions = SessionStore::new();

    // Skills initialization — use SkillService with filesystem provider
    let mut skill_service =
        SkillService::new(persistence.clone(), Some(Arc::clone(&vector_matcher)))
            .with_local_skill_matcher(local_skill_matcher.clone());
    let roots = config.skill_source_roots.clone().unwrap_or_else(|| {
        let mut roots = vec![std::path::PathBuf::from("skills")];
        if let Some(home) = standard_agent_skills_dir() { roots.push(home); }
        roots
    });
    for (index, root) in roots.into_iter().enumerate() {
        info!(name: "skills.source.configured", source = %root.display(), "Configured explicit skill source");
        let provider: Arc<dyn SkillStorageProvider> = Arc::new(FilesystemStorageProvider::new(
            format!("filesystem-skills-{index}"), "Filesystem Skills", root,
        ));
        skill_service.add_provider(provider);
    }
    // Register the database provider so skills pushed via the API are reloaded
    // after a restart. The DB provider is added after the filesystem provider
    // so API-pushed skills (provider_id = "api") take precedence on name conflict.
    if let Some(ref persistence_layer) = persistence {
        let db_provider: Arc<dyn SkillStorageProvider> = Arc::new(DatabaseStorageProvider::new(
            "db-skills",
            "Database Skills",
            Arc::clone(persistence_layer),
        ));
        skill_service.add_provider(db_provider);
    }
    info!(name: "startup.step", step = 6, stage = "skill_service_init", "UAR startup progress");
    match skill_service.initialize().await {
        Ok(()) => {
            if let Err(error) = skill_service.reconcile_config_skills().await {
                tracing::error!(?error, "Failed to reconcile configuration skills");
            }
            skill_service
                .reconcile_standard_agent_skills()
                .await
                .map_err(|error| {
                    anyhow::anyhow!("failed to reconcile standard agent skills: {error:#}")
                })?;
        }
        Err(error) => {
            eprintln!("Warning: Failed to initialize skills: {error:?}");
        }
    }
    startup_checkpoint!("skill service initialization");
    let skills = skill_service.registry().clone();
    let skill_service = Arc::new(skill_service);

    // Load built-in (Manifest-kind, Builtin-origin) skills from the active
    // skill-pack root (CH-16: env override -> sibling checkout -> installed
    // plugin -> embedded submodule, see pack_detection). Failure here is
    // non-fatal.
    {
        let (builtins, pack_provenance) =
            uar::runtime::skills::reviewed_coverage::discover_host_builtin_skills().await;
        info!(
            name: "skills.pack.resolved",
            source = ?pack_provenance.source,
            root = %pack_provenance.root.display(),
            version = pack_provenance.version.as_deref().unwrap_or("<unknown>"),
            skill_count = builtins.len(),
            "Resolved active skill-pack root"
        );
        if !builtins.is_empty() {
            skill_service.register_builtins(builtins).await;
        }
    }
    startup_checkpoint!("built-in skill registration");

    if settings_manager.is_none() && !sidecar_mode {
        for (name, entry) in mcp.server_entries() {
            mcp.upsert_server(name, entry).await?;
        }
    }
    let native_tools = uar::runtime::native_skills::startup_config(
        &config.native_tools,
        settings_manager.as_deref(),
    )
    .await?;
    uar::runtime::native_skills::register_builtins(
        &native_skill_registry,
        &native_tools,
        persistence.clone(),
    )
    .await?;
    startup_checkpoint!("native skill registration");
    let native_skill_count = native_skill_registry.len().await;
    info!(
        "Native skill registry initialized with {} skills",
        native_skill_count
    );
    governance_mutation.activate_admission_tokens()?;
    let governance_boot_status = governance_status.snapshot();
    info!(
        boot_instance_id = %governance_boot_status.boot_instance_id,
        revision = governance_boot_status.revision,
        effective_enabled = governance_boot_status.effective_enabled,
        may_disable = governance_boot_status.may_disable,
        "Governance boot posture finalized"
    );

    // Initialize Governance Policy Engine (before RunManager so it can gate the
    // orchestrator tool loop in addition to the HTTP governance layer).
    info!(name: "startup.step", step = 5, stage = "governance_engine", "UAR startup progress");
    // A build without Cedar may start only after the runtime authority proves
    // the constrained loopback governance-off posture. Governed startup below
    // rejects the unavailable engine rather than substituting permit-all.
    #[cfg(not(feature = "cedar-governance"))]
    warn!(
        name: "governance.engine.absent",
        feature = "cedar-governance",
        effective_state = ?governance_boot_status.effective_state,
        "No Cedar engine is compiled in; only the constrained local governance-off posture can start"
    );
    let governance_engine = match GovernanceEngine::load_from_dir("policies").await {
        Ok(engine) => {
            let policy_count = engine.policy_count().await;
            info!(
                policy_count,
                "Governance policy engine loaded"
            );
            Arc::new(engine)
        }
        Err(e) => {
            if governance_boot_status.effective_enabled {
                return Err(anyhow::anyhow!(
                    "Governed startup requires a readable nonempty valid Cedar policy set: {e}"
                ));
            }
            warn!(
                error = %e,
                effective_state = ?governance_boot_status.effective_state,
                "Cedar policy is unavailable in the constrained local governance-off posture"
            );
            Arc::new(GovernanceEngine::new())
        }
    };
    startup_checkpoint!("governance engine initialization");

    let a2ui_realtime_backbone = uar::a2ui::realtime::InMemoryReplayBackbone::new();

    // Reserve dependency order before acquiring manager-owned producers.
    let execution_owner_scope = shutdown_coordinator.supervisor.register("execution-owner", "uar-host").await?;
    startup_checkpoint!("execution owner registration");
    let history_scope = shutdown_coordinator.supervisor.register("run-history", "uar-host").await?;
    startup_checkpoint!("run history registration");
    let manager_scope = shutdown_coordinator.supervisor.register("run-manager", "uar-host").await?;
    startup_checkpoint!("run manager registration");
    let prompt_cache_provider: Arc<dyn PromptCacheProvider> =
        match SurrealMemPromptCacheProvider::new().await {
            Ok(provider) => Arc::new(provider),
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "failed to initialize prompt cache provider: {e}"
                ));
            }
        };
    startup_checkpoint!("prompt cache provider initialization");

    let run_manager = Arc::new({
        let mut rm = RunManager::new(
            llm_config.clone(),
            Arc::clone(&mcp),
            sessions.clone(),
            Arc::clone(&skills),
            Arc::clone(&vector_matcher),
            persistence.clone(),
        )
        .await
        .attach_lifecycle(manager_scope.clone())
        .with_prompt_cache_provider(Arc::clone(&prompt_cache_provider))
        .with_agent_graph(agent_graph)
        .with_skill_service(Arc::clone(&skill_service))
        .with_local_skill_matcher(local_skill_matcher.clone())
        .with_skill_required_roles(config.security.skill_required_roles.clone())
        .with_credential_policy(Arc::clone(&credential_policy))
        .with_mcp_runtime(projected_mcp_runtime.clone(), Arc::clone(&mcp_environment))
        .with_harness_config(config.harness.clone())
        .with_world_state_config(config.project_instructions.clone(), config.world_state)
        .with_provider_registry(Arc::clone(&provider_registry))
        .with_native_skills(Arc::clone(&native_skill_registry))
        .with_a2a_config(&effective_a2a_config)
        .with_a2ui_backbone(Arc::clone(&a2ui_realtime_backbone))
        .with_retention_config(config.runs, config.sessions)
        .with_message_context_strategy(config.context_strategy.clone())
        .with_governance_engine(Arc::clone(&governance_engine))
        .with_governance_gate(governance_gate.clone())
        .with_failover_config(config.failover.clone())
        .with_resilience_policy(uar::settings::resilience_policy::ResiliencePolicy::from(
            &config.resilience,
        ))
        .with_admission_timeout(std::time::Duration::from_millis(config.resilience.admission_timeout_ms))
        .with_global_cost_budget(config.llm.budget.as_ref())
        .await;
        if let Some(endpoint) = config.server.orchestrator_a2a_peer.as_deref() {
            rm = rm.with_direct_a2a_graph_peer(endpoint)?;
        }
        if let Some(policy) = routing_policy {
            rm = rm.with_routing_policy(policy);
        }
        if let Some(ref manager) = settings_manager {
            rm = rm.with_settings_manager(Arc::clone(manager));
        }
        if let Some(runner) = crate::sandbox::platform::configured_isolated_runner()? {
            rm = rm.with_sandbox_runner(runner);
        }
        if let Some(ref svc) = provider_service {
            rm = rm.with_provider_service(Arc::clone(svc));
        }
        rm
    });
    startup_checkpoint!("run manager construction");
    #[cfg(feature = "postgres-backend")]
    if !sidecar_mode
        && primary_addr.ip().is_loopback()
        && !config.security.is_remote()
        && let (Some(pool), Some(settings)) = (live_config_pool, settings_manager.as_ref())
    {
        config_manager.attach_live_default(uar::settings::config_default::LiveConfigDefault {
            pool,
            registry: Arc::clone(&provider_registry),
            settings: Arc::clone(settings),
            run_manager: Arc::clone(&run_manager),
        })?;
    }

    let history_owner = Arc::clone(&run_manager);
    history_scope.set_finalizer(async move { history_owner.shutdown_run_history().await })?;
    startup_checkpoint!("run history finalizer registration");
    history_scope.mark_ready()?;
    manager_scope.mark_ready()?;
    startup_checkpoint!("run manager lifecycle readiness");

    // Root run-cancellation token: cancelling it on shutdown aborts all
    // in-flight runs (they emit a terminal `Cancelled` event) within the drain
    // window, instead of being killed abruptly at process teardown.
    let run_cancellation_root = run_manager.root_cancellation_token();
    run_manager.spawn_retention_sweeper(run_cancellation_root.clone());
    let sandbox_manager = Arc::clone(&run_manager);

    // Provider health follows actual call outcomes and explicit host commands.
    // A periodic probe is not lifecycle evidence.

    // Initialize Global Rate Limiter
    #[allow(clippy::cast_sign_loss)]
    let burst_size = config.resilience.burst_size.max(0.0) as u32;
    let rate_limiter = Arc::new(uar::security::rate_limit::AppRateLimiter::new(
        config.resilience.requests_per_second,
        burst_size,
    ));

    // Initialize Actor Collaboration System
    let actor_system = Arc::new(ActorCollaboration::new(Arc::clone(&run_manager)));
    let actor_owner = Arc::clone(&actor_system);
    shutdown_coordinator.supervisor.register_with_finalizer("actors", "uar-host",
        async move { actor_owner.shutdown_all().await }).await?;
    startup_checkpoint!("actor lifecycle registration");
    let sandbox_owner = Arc::clone(&sandbox_manager);
    shutdown_coordinator.supervisor.register_with_finalizer("sandboxes", "uar-host", async move {
        let mut failures = Vec::new();
        if let Err(error) = sandbox_owner.shutdown_graph_roots().await { failures.push(error.to_string()); }
        if let Err(error) = sandbox_owner.shutdown_terminals().await { failures.push(error.to_string()); }
        if let Err(error) = sandbox_owner.shutdown_sandboxes().await { failures.push(error.to_string()); }
        anyhow::ensure!(failures.is_empty(), "sandbox finalization failed: {}", failures.join("; "));
        Ok(())
    }).await?;
    startup_checkpoint!("sandbox lifecycle registration");
    info!("Actor collaboration system initialized");

    // Initialize API Key Service
    let api_key_service = Arc::new(
        ApiKeyService::new(
            Arc::clone(&api_key_storage),
            config.security.jwt_secret.expose_secret(),
        )
        .with_security_config(&config.security)?,
    );
    info!("API key service initialized");

    // Initialize Compiler Service
    let compiler_service = if let Some((spec_store, session_store)) = compiler_storage {
        info!("Initializing Compiler Service with persistent storage");
        Arc::new(uar::compiler::CompilerService::new(
            spec_store,
            session_store,
        ))
    } else {
        info!("Initializing Compiler Service with in-memory storage");
        Arc::new(uar::compiler::CompilerService::in_memory())
    };
    info!("Compiler service initialized");
    let collaboration_catalog = Arc::new(
        uar::compiler::collaboration::CollaborationCatalogService::new(collaboration_storage)
            .with_skill_service(Arc::clone(&skill_service))
            .with_provider_registry(Arc::clone(&provider_registry))
            .with_service_instance(Arc::clone(&service_instance)),
    );
    let _owns_team_catalog = if team_execution_available {
        match collaboration_catalog.acquire_execution_owner().await {
            Ok(_) => true,
            Err(error) => { tracing::warn!(%error, "Team catalog is read-only for this executor"); false }
        }
    } else { false };
    startup_checkpoint!("collaboration execution ownership acquisition");
    let execution_owner = Arc::clone(&collaboration_catalog);
    execution_owner_scope.set_finalizer(async move {
        if !_owns_team_catalog { return Ok(()); }
        execution_owner.drain_execution_owner().await?;
        execution_owner.release_execution_owner().await?;
        Ok(())
    })?;
    startup_checkpoint!("execution owner finalizer registration");
    execution_owner_scope.mark_ready()?;
    startup_checkpoint!("execution owner readiness");
    info!("Collaboration package catalog initialized");

    // Registration must precede observer/team startup and every external
    // admission. An opted-in but unqualified controller fails startup.
    let supervisor_recovery = if let Some(supervisor_config) = config.supervisor_recovery.clone() {
        let host = Arc::new(uar::runtime::supervisor::SupervisorRecoveryHost::new(
            Arc::clone(&persistence_layer), supervisor_config,
        )?);
        let identity = collaboration_catalog.execution_identity()?;
        host.register(run_manager.runtime_epoch(), &identity.incarnation_id, &run_cancellation_root).await?;
        Some(host)
    } else { None };
    startup_checkpoint!("supervisor recovery registration");

    let team_execution_runtime = uar::runtime::team_execution::TeamExecutionRuntime::new(
        Arc::clone(&collaboration_catalog),
        Arc::clone(&run_manager),
        Arc::clone(&persistence_layer),
        team_execution_available,
    );

    let team_owner = Arc::clone(&team_execution_runtime);
    shutdown_coordinator.supervisor.register_with_finalizer("team-execution", "uar-host",
        async move { team_owner.shutdown().await }).await?;
    startup_checkpoint!("team execution lifecycle registration");

    let agent_instance_controller = uar::runtime::instance::AgentInstanceController::new(
        Arc::clone(&run_manager),
        Arc::clone(&actor_system),
        Arc::clone(&persistence_layer),
        Arc::clone(&collaboration_catalog),
    );
    let observer_controller = uar::runtime::observer::ObserverController::new(
        Arc::clone(&agent_instance_controller),
        Arc::clone(&persistence_layer),
    );
    let schedule_controller = uar::runtime::schedules::ScheduleController::new(
        Arc::clone(&collaboration_catalog), Arc::clone(&agent_instance_controller),
    );
    observer_controller.attach_schedules(Arc::clone(&schedule_controller)).await;
    uar::runtime::native_skills::schedules::register(
        &native_skill_registry, Arc::clone(&schedule_controller),
    ).await?;
    let followup_controller = uar::runtime::followups::FollowupController::new(
        Arc::clone(&collaboration_catalog), Arc::clone(&agent_instance_controller),
    );
    observer_controller.attach_followups(Arc::clone(&followup_controller)).await;
    uar::runtime::native_skills::followups::register(
        &native_skill_registry, Arc::clone(&followup_controller),
    ).await?;
    let channel_observer_controller = uar::runtime::observer::ChannelObserverController::new(
        Arc::clone(&agent_instance_controller),
        Arc::clone(&persistence_layer),
    );
    if persistence_layer.supports_durable_observers() {
        let observer_owner = Arc::clone(&observer_controller);
        shutdown_coordinator.supervisor.register_with_finalizer("observers", "uar-host", async move {
            let report = observer_owner.close().await;
            anyhow::ensure!(report.released, "observer closure failed: {:?}", report.failures);
            Ok(())
        }).await?;
        startup_checkpoint!("observer lifecycle registration");
        observer_controller.start();
        startup_checkpoint!("observer worker admission");
    }

    let full_harness_authority = Arc::new(uar::api::full_harness::FullHarnessTaskAuthority::new(
        Arc::clone(&run_manager),
        config.runs,
    ));
    info!("Process-ephemeral full-harness task authority initialized");

    let delegation_grants = Arc::new(
        uar::security::delegation_grants::DelegationGrantAuthority::new(
            service_instance.descriptor().instance.id.clone(),
            full_harness_authority.runtime_descriptor().runtime_epoch,
        ),
    );
    let sidecar_guard = launch_token.map(|token| {
        Arc::new(
            SidecarGuard::new(token, primary_addr.port())
                .with_delegation_grants(Arc::clone(&delegation_grants)),
        )
    });

    // Both A2A transports share the existing mailbox/persisted-thread host.
    #[cfg(feature = "a2a-transport")]
    let a2a_state = Arc::new(uar::api::a2a::A2AState {
        admission: run_manager.clone(),
        grpc_url: _a2a_grpc_listener.as_ref().map(|listener| listener.local_addr()
            .map(|address| format!("http://{}:{}", config.server.host, address.port())))
            .transpose()?,
        threads: Arc::new(
            uar::api::a2a::thread_service::A2AThreadService::new(Arc::clone(&actor_system))
                .with_instance_id(service_instance.descriptor().instance.id.clone())
                .with_full_harness(Arc::clone(&full_harness_authority))
                .with_run_api(Arc::new(uar::api::routes::RunApiState {
                    manager: Arc::clone(&run_manager),
                    collaboration_catalog: Arc::clone(&collaboration_catalog),
                    service_instance: Arc::clone(&service_instance),
                }))
                .with_guardrails(config.guardrails.clone()),
        ),
        security: config.security.clone(),
        base_url: format!("http://{}:{}", config.server.host, config.server.port),
    });
    #[cfg(feature = "a2a-transport")]
    info!("A2A state initialized");
    let federated_agent_registry: Arc<dyn uar::api::a2a::AgentRegistry> = agent_registry
        .unwrap_or_else(|| Arc::new(crate::uar::api::a2a::registry::InMemoryAgentRegistry::new()));

    let user_settings_store = Arc::new(
        crate::uar::runtime::user_settings_store::UserSettingsStore::new(Arc::clone(
            &persistence_layer,
        )),
    );

    let state = AppState {
        sidecar_mode,
        mcp: Arc::clone(&mcp),
        #[cfg(feature = "response-quality")]
        orchestrator,
        sessions,
        run_manager,
        ingest_service,
        vector_matcher: Arc::clone(&vector_matcher),
        embedding_backend: Arc::clone(&embedding_backend),
        persistence: persistence.clone(),
        rate_limiter,
        config: Arc::clone(&config),
        config_manager: Arc::clone(&config_manager),
        skill_service: Arc::clone(&skill_service),
        provider_registry: Arc::clone(&provider_registry),
        model_router: Arc::new(crate::llm::ModelRouter::new(Arc::clone(&provider_registry))),
        native_skill_registry: Arc::clone(&native_skill_registry),
        federated_agent_registry: Arc::clone(&federated_agent_registry),
        actor_system: Arc::clone(&actor_system),
        governance_engine: Arc::clone(&governance_engine),
        api_key_service: Some(Arc::clone(&api_key_service)),
        credential_policy: Arc::clone(&credential_policy),
        provider_service: provider_service.clone(),
        compiler_service: Some(Arc::clone(&compiler_service)),
        collaboration_catalog: Arc::clone(&collaboration_catalog),
        settings_manager: settings_manager.clone(),
        memory_service: memory_service.clone(),
        live_bus: live_bus.clone(),
        prompt_cache_provider,
        user_settings_store: Arc::clone(&user_settings_store),
        a2ui_registry: uar::a2ui::registry::A2uiRegistry::with_builtins(),
        agent_sessions: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        #[cfg(feature = "wasm-runtime")]
        wasm_sandbox: {
            use crate::uar::runtime::wasm::{config::WasmConfig, sandbox::WasmSandbox};
            match WasmSandbox::new(WasmConfig::default()) {
                Ok(sb) => {
                    info!("Wasm sandbox runtime initialized");
                    Some(Arc::new(sb))
                }
                Err(e) => {
                    warn!(error = %e, "Failed to initialize Wasm sandbox — disabled");
                    None
                }
            }
        },
    };

    let provider_api_state = uar::api::providers::ProviderApiState {
        registry: Arc::clone(&state.provider_registry),
        settings_manager: state.settings_manager.clone(),
        provider_service: state.provider_service.clone(),
        admin_auth_required: config.security.settings_mutation_auth_required,
        admin_key: config.security.settings_admin_key.clone(),
    };
    let a2ui_api_state = uar::a2ui::routes::A2uiApiState {
        registry: Arc::clone(&state.a2ui_registry),
        run_manager: Arc::clone(&state.run_manager),
        realtime_backbone: Arc::clone(&a2ui_realtime_backbone),
        design_system_store: Arc::clone(&a2ui_design_system_store),
        persistence: persistence.clone(),
    };

    // ── Shared ingestion worker pool ─────────────────────────────────────────────
    // Built once before router assembly. A single `Arc` is cloned into both
    // knowledge-base router states so local admission shares one capacity bound.
    // The pool's ResourceScope retains the actual workers through shutdown;
    // Parking Lot supplies admission grants rather than worker ownership.
    let ingestion_pool_shared: Option<Arc<IngestionWorkerPool>> =
        if let (Some(p), Some(ingest)) = (&persistence, &state.ingest_service) {
            let ingestion_scope = shutdown_coordinator.supervisor.register("ingestion", "uar-host").await?;
            startup_checkpoint!("ingestion worker registration");
            match IngestionWorkerPool::new(
                0,   // auto-detect CPU count
                100, // locally waiting descriptors; durable backlog is separate
                Arc::clone(ingest),
                Arc::clone(p),
                Arc::clone(&config),
                ingestion_scope,
            ) {
                Ok(pool) => {
                    let pool = Arc::new(pool);
                    startup_checkpoint!("ingestion worker construction");
                    pool.start_durable_dispatch();
                    startup_checkpoint!("ingestion worker admission");
                    info!("Shared ingestion worker pool initialized (single instance)");
                    Some(pool)
                }
                Err(e) => {
                    tracing::error!("Failed to create shared ingestion pool: {:?}", e);
                    None
                }
            }
        } else {
            None
        };

    // Subscribe before initial discovery. Committed rows remain authoritative;
    // a reset or lag wakes the same reconciliation path as an ordinary change.
    let work_scope = shutdown_coordinator.supervisor.register("committed-work", "uar-host").await?;
    startup_checkpoint!("committed work registration");
    if let Some(bus) = live_bus.as_ref() {
        use uar::realtime::EntityTopic;
        for topic in [EntityTopic::CollaborationState, EntityTopic::ObserverSubscriptions,
            EntityTopic::AgentOccurrences, EntityTopic::IngestionJobs,
            EntityTopic::PrincipalIngestionJobs, EntityTopic::A2aBindings,
            EntityTopic::AguiRuns, EntityTopic::McpElicitations]
        {
            if let Some(mut changes) = bus.subscribe(topic) {
                let observer = Arc::clone(&observer_controller);
                let manager = Arc::clone(&state.run_manager);
                let ingestion = ingestion_pool_shared.clone();
                let stop = work_scope.cancellation_token();
                work_scope.spawn(format!("committed-{topic}"), async move {
                    loop {
                        tokio::select! {
                            () = stop.cancelled() => return Ok(()),
                            event = changes.recv() => match event {
                                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    observer.notify_work();
                                    manager.notify_committed_work();
                                    if topic == EntityTopic::McpElicitations {
                                        crate::mcp::interaction::McpInteractionChannel::notify_durable_change();
                                    }
                                    if let Some(pool) = &ingestion { pool.notify_committed(); }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                    anyhow::bail!("committed-work notification owner ended for {topic}");
                                }
                            }
                        }
                    }
                })?;
                startup_checkpoint!("committed work subscription admission");
            }
        }
    }
    observer_controller.observe_catalog_generations(&work_scope,
        collaboration_catalog.subscribe_catalog_generation())?;
    startup_checkpoint!("catalog generation subscription admission");
    observer_controller.notify_work();
    state.run_manager.notify_committed_work();
    if let Some(pool) = &ingestion_pool_shared { pool.notify_committed(); }
    work_scope.mark_ready()?;
    startup_checkpoint!("committed work readiness");

    // Build router
    // Memory MCP router — built before the main router so type inference is unambiguous.
    let mem_mcp_router: axum::Router<()> = if let Some(ref svc) = state.memory_service {
        uar::memory::mcp_server::memory_mcp_router(Arc::clone(svc))
    } else {
        axum::Router::new()
    };

    // UAR Runtime MCP router — exposes agent listing, run creation, skill inventory,
    // and spec compilation as MCP tools at /mcp/uar.
    let uar_mcp_router: axum::Router<()> = uar::mcp_server::uar_mcp_router_with_collaboration(
        Arc::clone(&state.run_manager),
        Arc::clone(&state.native_skill_registry),
        state.persistence.clone(),
        Arc::clone(&state.collaboration_catalog),
    );

    // Shared durable-replay backbone for A2UI surface state patches (Change
    // 20, a2ui-realtime-backbone-from-flint-realtime-fabric). Both A2UI
    // routers below share one instance so replay is consistent regardless
    // of which router a request comes through.
    #[cfg(feature = "a2a-transport")]
    let a2a_routes: axum::Router<AppState> = Router::new()
        .route(
            "/a2a/v1/compiler",
            post(uar::api::a2a::v1::handle_rpc).with_state(Arc::clone(&a2a_state)),
        )
        .route(
            "/a2a/v1/agents/{agent_id}",
            post(uar::api::a2a::v1::handle_agent_rpc).with_state(Arc::clone(&a2a_state)),
        )
        .route(
            "/a2a/agents/{agent_id}",
            post(uar::api::a2a::handler::handle_agent_rpc).with_state(Arc::clone(&a2a_state)),
        )
        .nest(
            "/a2a/compiler",
            uar::api::a2a::build_rpc_router().with_state::<AppState>(Arc::clone(&a2a_state)),
        )
        .nest(
            "/.well-known",
            uar::api::a2a::build_well_known_router().with_state::<AppState>(Arc::clone(&a2a_state)),
        )
        .nest(
            "/a2a/registry",
            uar::api::a2a::build_discovery_router().with_state::<AppState>(Arc::new(
                uar::api::a2a::DiscoveryApiState {
                    registry: Arc::clone(&federated_agent_registry),
                },
            )),
        );
    #[cfg(not(feature = "a2a-transport"))]
    let a2a_routes: axum::Router<AppState> = Router::new();

    // Compile-time trusted hosts may compose routes, but their handlers receive
    // the same identity/governance middleware as built-in ordinary API routes.
    let app = host_routes.unwrap_or_default();
    #[cfg(feature = "api-docs")]
    let app = app.merge(utoipa_swagger_ui::SwaggerUi::new("/api/docs").url(
        "/api/openapi.json",
        crate::uar::api::openapi::build_openapi_spec(),
    ));
    let app = if sidecar_mode {
        app.merge(uar::api::delegation_grants::build_router(Arc::clone(
            &delegation_grants,
        )))
    } else {
        app
    };
    let compiler_rest_available = !config.security.is_remote()
        && config.security.provider_credentials.mode
            != crate::uar::security::credentials::policy::CredentialTenancyMode::Shared;
    let app = app
        .route("/health", get(liveness_handler))
        .route("/healthz", get(liveness_handler))
        .route("/readyz", get(readiness_handler))
        .route("/api/uar/version", get(uar::api::version::version_handler))
        .route(
            "/api/uar/capabilities",
            get(uar::api::capabilities::capabilities_handler).with_state(Arc::new(
                uar::api::capabilities::CapabilitiesApiState {
                    service_instance: Arc::clone(&service_instance),
                    collaboration_catalog: Arc::clone(&collaboration_catalog),
                },
            )),
        )
        .route(
            "/api/uar/compatibility",
            post(uar::api::capabilities::compatibility_handler).with_state(Arc::new(
                uar::api::capabilities::CapabilitiesApiState {
                    service_instance: Arc::clone(&service_instance),
                    collaboration_catalog: Arc::clone(&collaboration_catalog),
                },
            )),
        )
        .route("/.well-known/uar-config", get(uar_config_schema_handler))
        .route(
            "/.well-known/uar-config/reload",
            post(uar_config_reload_handler),
        )
        .route("/.well-known/security.txt", get(security_txt_handler))
        .route("/api/models", get(api_models))
        .route("/api/catalog", get(api_catalog))
        .route("/api/uar/route", post(api_route_model))
        .route("/api/generate-title", post(api_generate_title))
        .route("/api/chat/completion", post(api_chat_completion))
        .route("/api/upload", post(uar::api::upload::upload_handler))
        .route("/api/live", get(uar::api::live::live_stream_all))
        .route("/api/live/{topic}", get(uar::api::live::live_stream))
        .route(
            "/api/attachments/{id}",
            get(uar::api::upload::serve_attachment_handler),
        )
        .route("/api/chat", any(legacy_chat_route_disabled))
        .route("/api/chat/{*path}", any(legacy_chat_route_disabled))
        .route("/api/sessions", any(legacy_sessions_route_disabled))
        .route("/api/uar/persistence/capabilities", get(persistence_capabilities_handler))
        .route("/api/uar/sessions", get(owner_sessions_snapshot))
        .route("/api/sessions/{*path}", any(legacy_sessions_route_disabled))
        .nest(
            "/api/uar",
            uar::api::router()
                .with_state::<AppState>(Arc::new(uar::api::routes::RunApiState {
                    manager: Arc::clone(&state.run_manager),
                    collaboration_catalog: Arc::clone(&state.collaboration_catalog),
                    service_instance: Arc::clone(&service_instance),
                }))
                .merge(
                    uar::api::mcp_interactions::build_router(config.security.clone())
                        .with_state::<AppState>(Arc::new(uar::api::routes::RunApiState {
                            manager: Arc::clone(&state.run_manager),
                            collaboration_catalog: Arc::clone(&state.collaboration_catalog),
                            service_instance: Arc::clone(&service_instance),
                        })),
                )
                .merge(
                    uar::a2ui::routes::build_response_router()
                        .with_state::<AppState>(a2ui_api_state.clone()),
                ),
        )
        .nest(
            "/api/uar/ag-ui",
            uar::api::agui::build_router(config.security.clone())
                .with_state::<AppState>(Arc::new(uar::api::routes::RunApiState {
                    manager: Arc::clone(&state.run_manager),
                    collaboration_catalog: Arc::clone(&state.collaboration_catalog),
                    service_instance: Arc::clone(&service_instance),
                })),
        )
        .nest(
            "/api/uar/full-harness/v1",
            uar::api::full_harness::build_router().with_state::<AppState>(Arc::new(
                uar::api::full_harness::FullHarnessApiState {
                    authority: Arc::clone(&full_harness_authority),
                    contexts: Arc::new(uar::api::full_harness::DelegatedHostContexts::new(
                        Arc::clone(&delegation_grants),
                    )),
                    runs: Arc::new(uar::api::routes::RunApiState {
                        manager: Arc::clone(&state.run_manager),
                        collaboration_catalog: Arc::clone(&state.collaboration_catalog),
                        service_instance: Arc::clone(&service_instance),
                    }),
                },
            )),
        )
        .nest(
            "/api/uar/agent-instances/v1",
            uar::api::agent_instances::build_router()
                .with_state::<AppState>(Arc::clone(&agent_instance_controller)),
        )
        .nest(
            "/api/uar/observers/v1",
            uar::api::observers::build_router()
                .with_state::<AppState>(Arc::clone(&observer_controller)),
        )
        .nest(
            "/api/uar/channel-observers/v1",
            uar::api::channel_observers::build_router()
                .with_state::<AppState>(Arc::clone(&channel_observer_controller)),
        )
        // Skills API
        .nest(
            "/api/uar/skills",
            uar::api::skills::build_router()
                .with_state(Arc::clone(&state.skill_service))
                .merge(
                    uar::api::skills::build_deployment_catalog_router().with_state(Arc::new(
                        uar::api::skills::SkillDeploymentCatalogState {
                            service: Arc::clone(&state.skill_service),
                            admin_key: config.security.settings_admin_key.clone(),
                        },
                    )),
                ),
        )
        // Agent-Skills Bindings API
        .nest(
            "/api/uar/agents",
            uar::api::skills::build_agent_skills_router()
                .with_state(Arc::clone(&state.skill_service)),
        )
        // Providers API
        .nest(
            "/api/uar/providers",
            uar::api::providers::build_router(provider_api_state.clone())
                .with_state(provider_api_state.clone()),
        )
        // Discovery API (agents, sessions, skills, tools catalogs)
        .nest(
            "/api/uar/discovery",
            uar::api::discovery::build_router().with_state(state.clone()),
        )
        // Auth API (API key management)
        .nest(
            "/api/uar/auth",
            uar::api::auth::build_router().with_state(Arc::new(uar::api::auth::AuthApiState {
                api_key_service: Arc::clone(&api_key_service),
            })),
        )
        // Compiler API (spec management + compilation)
        .nest(
            "/api/uar/compiler",
            uar::api::compiler::build_router(compiler_rest_available).with_state(Arc::new(
                uar::api::compiler::CompilerApiState {
                    compiler_service: Arc::clone(&compiler_service),
                    persistence: persistence.clone(),
                },
            )),
        )
        // Collaboration package catalog and private deployment bindings.
        .nest(
            "/api/v1/collaboration",
            uar::api::collaboration::build_router().with_state(Arc::new(
                uar::api::collaboration::CollaborationApiState {
                    service: Arc::clone(&collaboration_catalog),
                    admin_key: config.security.settings_admin_key.clone(),
                    service_instance: Arc::clone(&service_instance),
                    runtime: Arc::clone(&team_execution_runtime),
                    instances: Arc::clone(&agent_instance_controller),
                },
            )),
        )
        // Actors API
        .nest(
            "/api/uar/actors",
            uar::api::actors::build_router().with_state(Arc::clone(&state.actor_system)),
        )
        // Settings API (runtime config administration)
        .merge(uar::api::supervisor::router(uar::api::supervisor::SupervisorApiState {
            host: supervisor_recovery.clone(),
            catalog: Arc::clone(&collaboration_catalog),
            cancellation: run_cancellation_root.clone(),
        }))
        .nest("/api/uar/schedules", uar::api::schedules::build_router()
            .with_state(Arc::clone(&schedule_controller)))
        .nest("/api/uar/followups", uar::api::followups::build_router()
            .with_state(Arc::clone(&followup_controller)))
        .merge(uar::api::assistant_capabilities::router(uar::api::assistant_capabilities::AssistantApiState {
            app: state.clone(),
            schedules: Arc::clone(&schedule_controller),
            followups: Arc::clone(&followup_controller),
            supervisor_registered: supervisor_recovery.is_some(),
        }))
        .merge(uar::api::effective_settings::router(uar::api::effective_settings::EffectiveSettingsState {
            app: state.clone(),
            governance: governance_status.clone(),
        }))
        .nest(
            "/api/uar/settings",
            uar::api::settings::build_router().with_state(Arc::new(
                uar::api::settings::SettingsApiState {
                    settings_manager: settings_manager.clone(),
                    governance_status: Some(governance_status.clone()),
                    settings_mutation_auth_required: config
                        .security
                        .settings_mutation_auth_required,
                    settings_admin_key: config.security.settings_admin_key.clone(),
                    embedding_backend: Some(Arc::clone(&embedding_backend)),
                    embedding_base_config: Some(embedding_config.clone()),
                    embedding_failover: embedding_failover.clone(),
                    registered_hosts: config.security.registered_hosts.clone(),
                    host_tools: Some(Arc::new(
                        uar::api::effective_settings::AppHostToolFacts(state.clone()),
                    )),
                },
            )),
        )
        // Per-user settings API (prompt caching preferences etc.)
        .nest(
            "/api/uar/user",
            uar::api::user_settings::build_router().with_state(Arc::clone(&user_settings_store)),
        )
        // Per-user provider credential API (multi-tenant BYO keys)
        .nest(
            "/api/uar/credentials",
            uar::api::credentials::build_router().with_state(uar::api::credentials::CredentialApiState {
                policy: Arc::clone(&state.credential_policy),
                service: state.provider_service.clone(),
            }),
        )
        .nest(
            "/api/uar/accounting",
            uar::api::accounting::build_router().with_state(state.clone()),
        )
        // Admin Memory API (CRUD)
        .nest(
            "/api/admin/memories",
            uar::api::memory_admin::build_router().with_state(state.clone()),
        )
        // Memory MCP HTTP endpoint — exposes the full in-process memory MCP server
        // over streamable-HTTP so Claude Desktop and other MCP clients can connect.
        // Uses nest_service (not nest) because mem_mcp_router is Router<()> and
        // the outer router is Router<AppState> — nest_service accepts any Service.
        .nest_service(&config.memory.mcp_http_path, mem_mcp_router)
        // UAR Runtime MCP endpoint — exposes agent registry, run creation, skill
        // inventory, and spec compilation as MCP tools at /mcp/uar.
        .nest_service("/mcp/uar", uar_mcp_router)
        // A2UI schema listing endpoint
        .nest(
            "/api/uar/presentations",
            uar::api::presentations::build_router().with_state(Arc::clone(&persistence_layer)),
        )
        .nest(
            "/api/uar/a2ui",
            uar::a2ui::routes::build_schema_router().with_state(a2ui_api_state),
        )
        // Tool-call approval HITL gate: POST /api/uar/runs/{run_id}/approval
        .route(
            "/api/uar/runs/{run_id}/approval",
            post(handle_tool_call_approval),
        )
        .merge(a2a_routes)
        // Knowledge Base API
        .nest("/api/uar/knowledge-bases", {
            // Use the shared ingestion pool (single instance, hoisted above).
            let ingestion_pool = ingestion_pool_shared.clone();

            uar::api::knowledge::build_router().with_state(Arc::new(
                uar::api::knowledge::KnowledgeApiState {
                    persistence: persistence
                        .clone()
                        .expect("Persistence required for KB API"),
                    vector_matcher: Arc::clone(&vector_matcher),
                    ingestion_pool,
                    realtime_bus: live_bus.clone(),
                },
            ))
        })
        // ── Short-path aliases (frontend uses /api/X without the /uar/ prefix) ──────────
        // Providers: GET/POST /api/providers, GET/PUT/DELETE /api/providers/{id}, etc.
        .nest(
            "/api/providers",
            uar::api::providers::build_router(provider_api_state.clone())
                .with_state(provider_api_state.clone()),
        )
        // Skills: GET /api/skills, GET/DELETE /api/skills/{id}, etc.
        .nest(
            "/api/skills",
            uar::api::skills::build_router()
                .with_state(Arc::clone(&state.skill_service))
                .merge(
                    uar::api::skills::build_deployment_catalog_router().with_state(Arc::new(
                        uar::api::skills::SkillDeploymentCatalogState {
                            service: Arc::clone(&state.skill_service),
                            admin_key: config.security.settings_admin_key.clone(),
                        },
                    )),
                ),
        )
        // Agent–skill bindings: GET/PUT /api/agents/{id}/skills, etc.
        .nest(
            "/api/agents",
            uar::api::skills::build_agent_skills_router()
                .with_state(Arc::clone(&state.skill_service)),
        )
        // Auth (API key management): GET/POST /api/auth/keys, DELETE /api/auth/keys/{id}
        .nest(
            "/api/auth",
            uar::api::auth::build_router().with_state(Arc::new(uar::api::auth::AuthApiState {
                api_key_service: Arc::clone(&api_key_service),
            })),
        )
        // Compiler: GET/POST /api/compiler/sessions, etc.
        .nest(
            "/api/compiler",
            uar::api::compiler::build_router(compiler_rest_available).with_state(Arc::new(
                uar::api::compiler::CompilerApiState {
                    compiler_service: Arc::clone(&compiler_service),
                    persistence: persistence.clone(),
                },
            )),
        )
        // Knowledge bases: GET/POST /api/knowledge, etc.
        .nest("/api/knowledge", {
            // Use the shared ingestion pool (alias path; same Arc as above).
            let ingestion_pool = ingestion_pool_shared.clone();
            uar::api::knowledge::build_router().with_state(Arc::new(
                uar::api::knowledge::KnowledgeApiState {
                    persistence: persistence
                        .clone()
                        .expect("Persistence required for KB API"),
                    vector_matcher: Arc::clone(&vector_matcher),
                    ingestion_pool,
                    realtime_bus: live_bus.clone(),
                },
            ))
        })
        // Discovery catalog endpoints: GET /api/agents (list), GET /api/tools
        // The agents router above handles /api/agents/{id}/skills CRUD;
        // the discovery handlers provide the flat catalog list.
        .route(
            "/api/agents",
            get(uar::api::discovery::list_agents).post(uar::api::discovery::create_agent),
        )
        .route(
            "/api/agents/{id}",
            get(uar::api::discovery::get_persisted_agent)
                .put(uar::api::discovery::update_agent_full)
                .patch(uar::api::discovery::patch_agent)
                .delete(uar::api::discovery::delete_agent),
        )
        .route("/api/tools", get(uar::api::discovery::list_tools))
        .route(
            "/api/tools/{name}/execute",
            post(uar::api::discovery::execute_tool),
        )
        // Standalone tool-definition CRUD (R11, operator ruling 2026-10-20).
        // Inner router owns POST /api/tools and GET/PUT/DELETE
        // /api/tools/{name}; it deliberately declares no GET "/" (outer owns
        // it) and no POST "/{name}/execute" (outer owns it) — axum 0.8
        // merges same-path routes across nest boundaries only for disjoint
        // methods, and the shared param name `{name}` keeps the matchit trie
        // consistent.
        .nest(
            "/api/tools",
            uar::api::tool_definitions::build_router().with_state(state.clone()),
        )
        .route("/api/uar/mcp/health", get(api_mcp_health))
        .nest(
            "/api/uar/mcp",
            uar::api::mcp_admin::build_router().with_state(state.clone()),
        )
        .route(
            "/api/uar/sessions/{id}/context-stats",
            get(api_context_stats),
        )
        // Agent session config: per-conversation overrides of agent defaults
        .route(
            "/api/uar/sessions/{id}/agent-config",
            get(uar::api::discovery::get_agent_session_config)
                .post(uar::api::discovery::save_agent_session_config),
        )
        .route(
            "/api/uar/sessions/{id}/effective-config",
            get(uar::api::discovery::get_effective_config),
        )
        .route(
            "/api/uar/sessions/{id}/prompt-caching",
            get(uar::api::discovery::get_effective_prompt_caching),
        )
        .route(
            "/api/uar/sessions/{id}",
            get(uar::api::discovery::get_session).delete(uar::api::discovery::delete_session),
        )
        .route(
            "/api/uar/conversations/{id}/policy",
            get(uar::api::discovery::get_conversation_policy)
                .put(uar::api::discovery::save_conversation_policy)
                .delete(uar::api::discovery::delete_conversation_policy),
        )
        .route("/api/uar/skills/reload", post(api_skills_reload))
        // ────────────────────────────────────────────────────────────────────────────
        .route("/api/ingest", post(uar::api::ingest::ingest_handler))
        .route(
            "/api/memory",
            post(uar::api::memory::save_memory_handler)
                .get(uar::api::memory::search_memory_handler),
        )
        .nest("/api/memory", uar::api::memory::controls_router())
        // Persistence info + SSE sync stream
        .route("/api/config/persistence", get(persistence_info_handler))
        .route("/api/config/reload-status", get(uar_config_reload_status_handler))
        .route("/api/uar/sync/stream", get(sync_stream_handler))
        .route("/api/{*path}", any(api_route_not_found))
        .route("/v1/chat/completions", post(api_chat_completion))
        .route("/v1/messages", post(api_messages))
        .route(
            "/v1/embeddings",
            post(uar::api::openai::embeddings::create_embeddings),
        )
        .route("/v1/models", get(api_v1_models))
        .route("/v1/models/{model_id}", get(api_v1_model_detail))
        .route("/metrics", get(api_metrics));
    // A sidecar serves no operator SPA or static files: the host's UI is the
    // only UI, and unmatched paths fall through to a plain 404.
    let app = if sidecar_mode {
        app
    } else {
        app
            // ── SPA client-side routes ────────────────────────────────────────
            // These paths are handled by React Router in the browser. When a user
            // hard-refreshes or navigates directly to one of them, the browser sends
            // a real GET request to the server. We explicitly serve index.html so
            // that React Router can take over and render the correct view.
            // Without this, ServeDir's not_found_service can race with the 404 path
            // in some middleware configurations and leak a 404 to the browser.
            .route("/", get(spa_index_handler))
            .route("/threads", get(spa_index_handler))
            .route("/admin", get(spa_index_handler))
            .route("/admin/{*path}", get(spa_index_handler))
            .route("/about", get(spa_index_handler))
            // Serve the React SPA from static/.
            // ServeDir serves /assets/*, /favicon.svg, /manifest.json etc. with correct MIME types.
            // The not_found_service fallback delivers index.html for any other unknown paths.
            .fallback_service({
                let dir = resolve_static_dir();
                let index = dir.join("index.html");
                ServeDir::new(dir).not_found_service(ServeFile::new(index))
            })
    };
    let app = app
        // Cedar governance: authorize ordinary requests carrying `X-Agent-Id`
        // against the loaded policy set. Direct tool execution is deliberately
        // excluded here: its handler binds the authenticated subject and the
        // RunManager exact-invocation boundary performs the Cedar decision.
        // Authentication is layered outside this middleware so only verified
        // UserContext state supplies the principal; the header is only a marker.
        //
        // "Permit-all by default" is literal without `cedar-governance`: the
        // facade's `is_allowed` returns `true` for every agent, action and
        // resource, so this layer is inert in a default build. See the
        // `governance.engine.absent` warning at startup.
        .layer(axum::middleware::from_fn_with_state(
            uar::governance::middleware::GovernanceMiddlewareState::new(
                Arc::clone(&state.governance_engine),
                governance_gate.clone(),
            ),
            uar::governance::middleware::governance_layer,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            uar::security::middleware::auth_middleware,
        ))
        // Apply Timeout Layer if not disabled
        // We use a large timeout if disabled instead of conditional layering to keep types consistent
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn(request_span_layer));

    // ── ACP (Agent Communication Protocol) endpoint ──────────────────────────
    // Mounted conditionally so zero overhead is incurred when disabled.
    let app = if config.acp.enabled {
        info!(path = %config.acp.path, "ACP server enabled");
        let acp_router = uar::api::acp::routes::AcpRouter::new(config.acp.auth_required)
            .into_router(Arc::new(state.clone()))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                uar::security::middleware::auth_middleware,
            ));
        app.nest_service(&config.acp.path, acp_router)
    } else {
        app
    };

    // We can't easily conditionally apply a layer in the chain if types differ.
    // Standard pattern:
    // let app = app.layer(...)
    // if condition { app = app.layer(...) } -> type changes!
    // Axum Router type changes with layers.
    // Actually, TimeoutLayer is a Service layer.

    // Instead of fighting types, we can use `ServiceBuilder` but even then.
    // A common workaround:
    // Configure all layers in a `ServiceBuilder`? No, same type issue.
    //
    // Option A: Use `BoxRoute` / `BoxService` (performance hit).
    // Option B: Always apply a layer, but make it a No-Op? `TimeoutLayer` doesn't have a no-op mode easily.
    // Option C: Middleware refactoring.

    // Actually, for timeouts, we likely ALWAYs want a timeout unless debugging.
    // But user requirement says "can be turned off".

    // Let's use `MapRequest` or similar? No.
    // Let's go with the `stack` approach if possible or accepted boilerplate.

    // Or we just accept the Box overhead? It's fine for this app.
    // `app.boxed()` ?

    // Let's try to just rebuild the router or use `tower::ServiceBuilder`.
    // Actually, `Router` has `layer`.

    // If I do:
    // let app = Router::new()...;
    // let app = if config.enabled { app.layer(Limit) } else { app };
    // This fails because `app` type changes.

    // Solution: `tower::util::OptionLayer`? No, maybe simpler:
    // Just wrap logic in a custom middleware that applies the timeout?
    // `Timeout` is a service, not just middleware fn.

    // Let's stick to adding them unconditionally for now BUT utilize a very large timeout if disabled?
    // "Timeout disabled" -> Duration::MAX?
    // That effectively disables it without changing types.

    let timeout_duration = if config.resilience.timeout_disabled {
        None
    } else {
        Some(Duration::from_millis(config.resilience.request_timeout_ms))
    };

    let app = app
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024)) // 10MB limit
        .layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let duration = timeout_duration;
                async move {
                    let path = req.uri().path().to_string();
                    if !should_apply_request_timeout(&path) {
                        return next.run(req).await;
                    }
                    let Some(duration) = duration else { return next.run(req).await; };
                    match tokio::time::timeout(duration, next.run(req)).await {
                        Ok(res) => res,
                        Err(_) => {
                            (StatusCode::REQUEST_TIMEOUT, "Request timed out").into_response()
                        }
                    }
                }
            },
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            uar::security::rate_limit::rate_limit_middleware,
        ));
    // A sidecar sends no CORS headers: its guard rejects every request that
    // carries an `Origin`, and no browser page may talk to it.
    let app = if sidecar_mode {
        app
    } else {
        app.layer(build_cors_layer(&config.server.cors_allowed_origins)?)
    };
    let snapshot_bus = state.live_bus.clone();
    let app = app
        .layer(axum::middleware::from_fn(
            |req: Request, next: Next| async move {
                let method = match req.method().as_str() {
                    "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS"
                    | "CONNECT" | "TRACE" => req.method().to_string(),
                    _ => "OTHER".to_owned(),
                };
                let path = req
                    .extensions()
                    .get::<axum::extract::MatchedPath>()
                    .map_or("unmatched", axum::extract::MatchedPath::as_str)
                    .to_owned();
                let timer = telemetry_metrics::request_timer();
                let response = next.run(req).await;
                let status = response.status().as_u16();
                let duration = timer.elapsed();
                telemetry_metrics::record_request(&method, &path, status, duration);
                response
            },
        ))
        .with_state(state);
    let snapshots = lifecycle_snapshot::LifecycleSnapshotService::new(app.clone());
    let app = app.route("/api/live/{topic}/snapshot", get(move |
        axum::extract::Path(topic): axum::extract::Path<String>, request: Request|
    {
        let snapshots = snapshots.clone();
        let bus = snapshot_bus.clone();
        async move {
            let Ok(topic) = topic.parse::<uar::realtime::EntityTopic>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if !topic.is_public() { return StatusCode::NOT_FOUND.into_response(); }
            let generation = bus.as_ref().and_then(|bus| bus.topic_state(topic))
                .map_or(0, |state| state.generation);
            let (parts, _) = request.into_parts();
            snapshots.response(topic, parts.headers, parts.extensions, generation).await
        }
    }));
    let http_scope = shutdown_coordinator
        .supervisor
        .register_external("http", "uar-host")
        .await?;
    startup_checkpoint!("HTTP lifecycle registration");
    let request_scope = http_scope.clone();
    let requests_stopping = run_cancellation_root.clone();
    let app = app.layer(axum::middleware::from_fn(move |request: Request, next: Next| {
        let scope = request_scope.clone();
        let stop = requests_stopping.clone();
        async move {
            if stop.is_cancelled() { return StatusCode::SERVICE_UNAVAILABLE.into_response(); }
            let lease = match scope.admit() {
                Ok(lease) => lease,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            let response = scope.run_in_scope(next.run(request)).await;
            let (parts, body) = response.into_parts();
            let stream = async_stream::stream! {
                let _lease = lease;
                let mut body = body;
                loop {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        item = scope.run_in_scope(body.frame()) => match item {
                            Some(item) => yield item,
                            None => break,
                        }
                    }
                }
            };
            Response::from_parts(parts, axum::body::Body::new(http_body_util::StreamBody::new(stream)))
        }
    }));
    http_scope.mark_ready()?;
    startup_checkpoint!("HTTP lifecycle readiness");
    // Outermost layer: the launch-token guard runs before every route, the
    // nested ACP service, the fallback and every other layer.
    let app = match sidecar_guard {
        Some(guard) => app.layer(axum::middleware::from_fn_with_state(
            guard,
            uar::security::sidecar_guard::enforce,
        )),
        None => app,
    };

    // ── A2A v0.3 gRPC transport ──────────────────────────────────────────────
    // Spawns a gRPC server on a separate port (default 50051) alongside HTTP,
    // sharing the root run-cancellation token so it drains at the same moment
    // in-flight runs are aborted (see the shutdown signal handler below).
    #[cfg(feature = "a2a-transport")]
    let grpc_scope = if let Some(a2a_grpc_listener) = _a2a_grpc_listener {
        let grpc_addr = a2a_grpc_listener.local_addr()?;
        let grpc_admission = governance_admission_tokens
            .iter()
            .find(|token| token.ingress_id() == "a2a-grpc")
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!("sealed governance inventory omitted A2A gRPC admission")
            })?;
        if !grpc_admission.is_active() {
            anyhow::bail!("A2A gRPC admission activated before governance finalization");
        }
        let grpc_service =
            crate::uar::api::a2a::grpc::GrpcAgentService::new(Arc::clone(&a2a_state))
                .with_api_key_service(Arc::clone(&api_key_service));
        let grpc_v1_service = crate::uar::api::a2a::grpc_v1::GrpcV1Service::new(Arc::clone(&a2a_state))
            .with_api_key_service(Arc::clone(&api_key_service));
        let scope = shutdown_coordinator
            .supervisor
            .register_external("a2a-grpc", "uar-host")
            .await?;
        startup_checkpoint!("A2A gRPC lifecycle registration");
        let grpc_shutdown = scope.cancellation_token();
        let runs_stopping = run_cancellation_root.clone();
        let process_stop = process_shutdown.clone();
        info!(name: "a2a.grpc.serving", address = %grpc_addr, "A2A gRPC transport serving");
        scope.spawn("grpc-listener", async move {
            let result = tonic::transport::Server::builder()
                .add_service(grpc_service.into_server())
                .add_service(grpc_v1_service.into_server())
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(a2a_grpc_listener),
                    async move {
                        tokio::select! {
                            () = grpc_shutdown.cancelled() => {}
                            () = runs_stopping.cancelled() => {}
                        }
                        info!(name: "a2a.grpc.shutdown", "A2A gRPC transport shutting down");
                    },
                )
                .await;
            if let Err(e) = result {
                if let Some(stop) = process_stop { stop.cancel(); }
                return Err(e.into());
            }
            Ok(())
        })?;
        startup_checkpoint!("A2A gRPC listener admission");
        scope.mark_ready()?;
        startup_checkpoint!("A2A gRPC lifecycle readiness");
        Some(scope)
    } else {
        None
    };

    if governance_admission_tokens
        .iter()
        .any(|token| !token.is_active())
    {
        anyhow::bail!("HTTP admission activated before governance finalization");
    }

    startup_checkpoint!("lifecycle dependency configuration");
    lifecycle_graph::configure(&shutdown_coordinator.supervisor).await?;
    startup_checkpoint!("lifecycle dependency configuration");
    for resource in shutdown_coordinator.supervisor.resources().await {
        startup_checkpoint!("resource readiness publication");
        anyhow::ensure!(resource.failure.is_none(), "startup resource {} failed: {:?}", resource.resource_id, resource.failure);
        if resource.state == crate::uar::runtime::lifecycle::LifecycleState::Registered {
            shutdown_coordinator.supervisor.resource_scope(&resource.resource_id).await?.mark_ready()?;
            startup_checkpoint!("resource readiness publication");
        }
    }
    startup_checkpoint!("startup readiness publication");
    startup_scope.mark_ready()?;
    drop(startup_operation);

    #[cfg(feature = "test-probes")]
    if std::env::var_os("UAR_TEST_READY_STDOUT").is_some() {
        println!("READY:{}", primary_addr.port());
        std::io::stdout().flush()?;
    }
    if std::env::var_os("UAR_LIFECYCLE_STDOUT").is_some() {
        let receipt = json!({"version": 1, "port": primary_addr.port(),
            "process_id": std::process::id(), "startup_generation": Uuid::new_v4(),
            "config_file": config_manager.watched_path().and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())});
        println!("UAR_READY:{receipt}");
        std::io::stdout().flush()?;
    }
    if let Some(ready) = ready {
        ready
            .send(primary_addr)
            .map_err(|_| anyhow::anyhow!("sidecar supervisor stopped before readiness"))?;
    }

    let shutdown_cleanup: Option<ShutdownCleanup> = None;
    let async_resource_cleanup = {
        let coordinator = shutdown_coordinator.clone();
        Arc::new(move || {
            let coordinator = coordinator.clone();
            Box::pin(async move {
                let report = coordinator.supervisor.shutdown().await;
                if !report.released || !report.failures.is_empty() || !report.unresolved_effects.is_empty() {
                    coordinator.record_cleanup_failure(&anyhow::anyhow!(
                        "host closure failed: {:?}; unresolved: {:?}", report.failures, report.unresolved_effects));
                }
            }) as Pin<Box<dyn Future<Output = ()> + Send + 'static>>
        }) as ShutdownAsyncCleanup
    };

    let http_result = serve_on_listener(
        listener,
        companion,
        app,
        config.server.shutdown_timeout_secs,
        shutdown_cleanup,
        Some(async_resource_cleanup),
        run_cancellation_root,
        http_shutdown,
        process_shutdown,
        shutdown_coordinator.clone(),
    )
    .await;

    #[cfg(feature = "a2a-transport")]
    if let Some(scope) = grpc_scope {
        let report = scope.close().await;
        if !report.released {
            shutdown_coordinator.record_cleanup_failure(&anyhow::anyhow!("gRPC closure failed: {:?}", report.failures));
        }
    }

    shutdown_coordinator.wait_for_cleanup().await;

    http_result.and(shutdown_coordinator.cleanup_result())
    }).await
}

/// Best-effort bind of the loopback companion address for dual-stack `localhost`.
///
/// When the primary host is an IPv4 address (`0.0.0.0` or `127.0.0.1`), clients
/// that resolve `localhost` to IPv6 `::1` would otherwise get connection-refused.
/// Binding `[::1]` on the same port closes that gap. Symmetrically, an IPv6
/// primary gets a `127.0.0.1` companion. Returns `None` (and logs) when no
/// companion applies (hostname primary) or the bind fails — startup never fails
/// because of this.
async fn bind_companion_listener(host: &str, port: u16) -> Option<tokio::net::TcpListener> {
    let companion_ip = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(_)) => "::1", // IPv4 primary → IPv6 loopback companion
        Ok(std::net::IpAddr::V6(_)) => "127.0.0.1", // IPv6 primary → IPv4 loopback companion
        Err(_) => return None,                // hostname or unparseable → no companion
    };
    let addr = format!("{companion_ip}:{port}");
    match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => {
            info!(
                name: "server.companion.bound",
                address = %addr,
                "Dual-stack companion listener bound"
            );
            Some(listener)
        }
        Err(e) => {
            tracing::warn!(
                name: "server.companion.skip",
                address = %addr,
                error = %e,
                "Could not bind dual-stack companion listener — continuing with primary only"
            );
            None
        }
    }
}

/// Start the supervised sidecar on a caller-provided, already-bound listener.
///
/// The readiness sender fires only after configuration, persistence, routes,
/// and the HTTP application are initialized. The listener remains owned by the
/// server for the entire startup path, so no other process can claim its port.
///
/// `launch_token` authenticates the host that launched the sidecar. Every
/// request must carry it, name `127.0.0.1:{port}` or `localhost:{port}` as its
/// authority, and carry no `Origin`. Sidecar mode also binds no companion or
/// A2A gRPC listener, serves no operator SPA or CORS headers, keeps tool
/// governance mandatory, and keeps the global MCP server list empty.
///
/// `bound_principal`, when present, binds every launch-token-authenticated
/// request to that one subject for the life of the process; `None` keeps the
/// shared sidecar behavior.
///
/// # Errors
///
/// Returns an error when runtime initialization or serving fails, or when the
/// supervising process drops the readiness receiver before startup completes.
pub async fn start_server_sidecar(
    config_manager: Arc<ConfigManager>,
    listener: tokio::net::TcpListener,
    launch_token: SidecarLaunchToken,
    bound_principal: Option<uar::security::sidecar_guard::SidecarBoundPrincipal>,
    ready: tokio::sync::oneshot::Sender<std::net::SocketAddr>,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    start_server_sidecar_with_control(
        config_manager,
        listener,
        launch_token,
        bound_principal,
        ready,
        http_shutdown,
        ServerLifecycleControl::default(),
    )
    .await
}

/// Start a sidecar with an inherited-pipe host management capability.
pub async fn start_server_sidecar_with_control(
    config_manager: Arc<ConfigManager>,
    listener: tokio::net::TcpListener,
    launch_token: SidecarLaunchToken,
    bound_principal: Option<uar::security::sidecar_guard::SidecarBoundPrincipal>,
    ready: tokio::sync::oneshot::Sender<std::net::SocketAddr>,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
    control: ServerLifecycleControl,
) -> anyhow::Result<()> {
    start_server_with_listener(
        config_manager,
        Some(listener),
        None,
        None,
        Some(ready),
        http_shutdown.clone(),
        http_shutdown,
        true,
        Some(launch_token.with_bound_principal(bound_principal)),
        Some(control),
        None,
    )
    .await
}

/// Start the server with caller-provided, already-bound HTTP and A2A gRPC listeners.
///
/// This preserves both socket reservations across configuration loading and server
/// startup. It is intended for supervisors and integration harnesses that need
/// collision-free ephemeral ports for every ingress.
///
/// Not a sidecar entry point: it installs no launch-token guard, keeps CORS and the
/// A2A gRPC listener, and must not be exposed to untrusted local clients. Use
/// [`start_server_sidecar`] for the host-authenticated sidecar.
///
/// # Errors
///
/// Returns an error when runtime initialization or serving fails, or when the
/// supervising process drops the readiness receiver before startup completes.
pub async fn start_server_with_listeners(
    config_manager: Arc<ConfigManager>,
    listener: tokio::net::TcpListener,
    a2a_grpc_listener: tokio::net::TcpListener,
    mcp_config_path: Option<std::path::PathBuf>,
    ready: tokio::sync::oneshot::Sender<std::net::SocketAddr>,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    start_server_with_listener(
        config_manager,
        Some(listener),
        Some(a2a_grpc_listener),
        mcp_config_path,
        Some(ready),
        http_shutdown,
        None,
        true,
        None,
        None,
        None,
    )
    .await
}

/// Start the server with caller-owned listeners and process shutdown signals.
///
/// This variant is intended for supervisors that own the complete server
/// lifecycle and must await resource cleanup before releasing the process.
///
/// Not a sidecar entry point: it installs no launch-token guard, keeps CORS and the
/// A2A gRPC listener, and must not be exposed to untrusted local clients. Use
/// [`start_server_sidecar`] for the host-authenticated sidecar.
pub async fn start_server_with_listeners_and_shutdowns(
    config_manager: Arc<ConfigManager>,
    listener: tokio::net::TcpListener,
    a2a_grpc_listener: tokio::net::TcpListener,
    mcp_config_path: Option<std::path::PathBuf>,
    ready: tokio::sync::oneshot::Sender<std::net::SocketAddr>,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
    process_shutdown: Option<tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    start_server_with_listener(
        config_manager,
        Some(listener),
        Some(a2a_grpc_listener),
        mcp_config_path,
        Some(ready),
        http_shutdown,
        process_shutdown,
        false,
        None,
        None,
        None,
    )
    .await
}

/// Compose trusted-host routes under the ordinary server's production identity,
/// governance and resource lifecycle. Callers own both bound listeners and must
/// await shutdown. This does not install routes from network or configuration
/// input, grant a verified identity, or provide the sidecar's launch-token guard.
pub async fn start_server_with_host_routes(
    config_manager: Arc<ConfigManager>,
    listener: tokio::net::TcpListener,
    a2a_grpc_listener: tokio::net::TcpListener,
    mcp_config_path: Option<std::path::PathBuf>,
    ready: tokio::sync::oneshot::Sender<std::net::SocketAddr>,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
    process_shutdown: Option<tokio_util::sync::CancellationToken>,
    host_routes: Router<AppState>,
) -> anyhow::Result<()> {
    start_server_with_listener(
        config_manager,
        Some(listener),
        Some(a2a_grpc_listener),
        mcp_config_path,
        Some(ready),
        http_shutdown,
        process_shutdown,
        false,
        None,
        None,
        Some(host_routes),
    )
    .await
}

async fn serve_on_listener(
    listener: tokio::net::TcpListener,
    companion: Option<tokio::net::TcpListener>,
    app: axum::Router,
    shutdown_timeout_secs: u64,
    shutdown_cleanup: Option<ShutdownCleanup>,
    shutdown_async_cleanup: Option<ShutdownAsyncCleanup>,
    run_cancellation_root: tokio_util::sync::CancellationToken,
    http_shutdown: Option<tokio_util::sync::CancellationToken>,
    process_shutdown: Option<tokio_util::sync::CancellationToken>,
    shutdown_coordinator: ShutdownCoordinator,
) -> anyhow::Result<()> {
    let addr = listener.local_addr()?;
    let shutdown_timeout = Duration::from_secs(shutdown_timeout_secs);

    info!(
        name: "server.started",
        address = %addr,
        shutdown_timeout_secs = shutdown_timeout_secs,
        "Server started"
    );

    // A `CancellationToken` (rather than a one-shot channel) fans the
    // graceful-shutdown trigger out to BOTH the primary and the optional
    // companion serve loops from the single signal-handler task.
    let http_shutdown = http_shutdown.unwrap_or_else(tokio_util::sync::CancellationToken::new);

    // Listener failure and explicit HTTP shutdown use the same owned finalizer
    // as process signals. Its join is required even when serving returns an error.
    let serving_ended = tokio_util::sync::CancellationToken::new();
    let shutdown_handler = {
        let cleanup_for_shutdown = shutdown_cleanup.clone();
        let async_cleanup_for_shutdown = shutdown_async_cleanup.clone();
        let run_cancellation_root = run_cancellation_root.clone();
        let http_shutdown = http_shutdown.clone();
        let shutdown_coordinator = shutdown_coordinator.clone();
        let serving_ended = serving_ended.clone();
        tokio::spawn(async move {
            let process_shutdown = process_shutdown.unwrap_or_default();
            tokio::select! {
                () = process_shutdown.cancelled() => {}
                () = http_shutdown.cancelled() => {}
                () = serving_ended.cancelled() => {}
            }
            shutdown_coordinator.begin(shutdown_timeout);
            info!(
                name: "server.shutdown",
                timeout_secs = shutdown_timeout.as_secs(),
                "Shutdown requested; awaiting owned resource completion"
            );
            // Abort in-flight runs first so they stop calling the LLM / tools and
            // emit a terminal Cancelled event before connections are drained.
            run_cancellation_root.cancel();
            // Stop both accept loops before joining work that they admitted.
            http_shutdown.cancel();
            // Start independent resource cleanup concurrently. A wedged ingestion
            // worker must not delay MCP transport cancellation and stdio closure.
            let blocking_cleanup_coordinator = shutdown_coordinator.clone();
            let blocking_cleanup = async move {
                if let Some(cleanup) = cleanup_for_shutdown {
                    if let Err(e) = tokio::task::spawn_blocking(move || cleanup()).await {
                        blocking_cleanup_coordinator.record_cleanup_failure(&anyhow::anyhow!(
                            "blocking cleanup panicked: {e}"
                        ));
                    }
                }
                info!(name: "server.shutdown.pool_drained", "Ingestion pool shut down");
            };
            let async_cleanup_coordinator = shutdown_coordinator.clone();
            let async_cleanup = async move {
                if let Some(cleanup) = async_cleanup_for_shutdown {
                    cleanup().await;
                }
                match async_cleanup_coordinator.cleanup_result() {
                    Ok(()) => {
                        info!(name: "server.shutdown.async_resources_closed", "Async resources shut down")
                    }
                    Err(error) => {
                        tracing::error!(%error, "Async resource shutdown remains unconfirmed")
                    }
                }
            };
            tokio::join!(blocking_cleanup, async_cleanup);
            shutdown_coordinator.mark_cleanup_complete();
        })
    };

    // Build a graceful-shutdown future bound to the shared cancellation token.
    // `log_drain` is only emitted by the primary listener to avoid duplicate logs.
    let shutdown_future = |log_drain: bool| {
        let http_shutdown = http_shutdown.clone();
        async move {
            http_shutdown.cancelled().await;
            if log_drain {
                info!(
                    name: "server.draining",
                    timeout_secs = shutdown_timeout.as_secs(),
                    "Draining in-flight HTTP connections"
                );
            }
        }
    };

    info!(name: "startup.step", step = 8, stage = "serving_http", "UAR startup progress");
    // ConnectInfo carries the accepted socket's peer address to auth_middleware,
    // which uses it (never a header) for the trusted-local loopback owner.
    let primary = axum::serve(
        listener,
        app.clone()
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_future(true));

    let serving_result: std::io::Result<()> = match companion {
        Some(companion_listener) => {
            if let Ok(companion_addr) = companion_listener.local_addr() {
                info!(
                    name: "server.started.companion",
                    address = %companion_addr,
                    "Dual-stack companion listener serving"
                );
            }
            let secondary = axum::serve(
                companion_listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_future(false));
            tokio::try_join!(primary, secondary).map(|_| ())
        }
        None => primary.await,
    };
    serving_ended.cancel();
    shutdown_handler
        .await
        .map_err(|error| anyhow::anyhow!("shutdown owner failed: {error}"))?;
    serving_result?;

    info!(name: "server.http_stopped", "HTTP listeners stopped");
    Ok(())
}

fn normalize_legacy_openai_base_url(llm_config: &mut crate::config::LlmConfig) {
    let Some(base_url) = llm_config.base_url.as_deref() else {
        return;
    };
    let normalized = base_url.trim().trim_end_matches('/');
    if normalized != "https://api.openai.com" && normalized != "https://api.openai.com/v1" {
        return;
    }

    let (provider_id, _) = crate::llm::registry::split_model_string_pub(&llm_config.model);
    if provider_id == "openai" && normalized == "https://api.openai.com" {
        llm_config.base_url = Some("https://api.openai.com/v1".to_string());
        return;
    }
    if provider_id == "openai" {
        return;
    }

    if let Some(provider_base_url) = crate::llm::registry::fallback_base_url(&provider_id) {
        tracing::warn!(
            provider_id = %provider_id,
            old_base_url = %base_url,
            new_base_url = %provider_base_url,
            "Replacing legacy OpenAI base URL for non-OpenAI provider model"
        );
        llm_config.base_url = Some(provider_base_url.to_string());
    }
}

fn build_cors_layer(origins: &[String]) -> anyhow::Result<CorsLayer> {
    let origins = origins
        .iter()
        .map(|origin| {
            anyhow::ensure!(
                !origin.is_empty() && origin != "*" && origin != "null",
                "server.cors_allowed_origins requires explicit non-null origins"
            );
            origin.parse::<HeaderValue>().map_err(|error| {
                anyhow::anyhow!("Invalid server.cors_allowed_origins entry: {error}")
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(CorsLayer::new()
        .allow_origin(origins)
        .allow_methods(Any)
        .allow_headers(Any))
}

/// POST /api/uar/runs/{run_id}/approval
///
/// Human-in-the-loop gate for pending tool calls.
///
/// Body: `{ "approved": true | false, "approval_id": "host-request-id" }`.
/// The exact originating ID is required for every root and child request.
/// Returns 200 if the run was waiting for this approval and it was resolved.
/// Returns 404 if no run with that id has a pending approval.
async fn handle_tool_call_approval(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<UserContext>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let approval_id = match body.get("approval_id") {
        Some(serde_json::Value::String(id)) if !id.trim().is_empty() => id.as_str(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "approval_id_required",
                    "message": "Submit the approval_id from the originating approval event or pending snapshot"})),
            )
                .into_response();
        }
    };
    let Some(approved) = body.get("approved").and_then(|value| value.as_bool()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "approval_decision_required", "message": "approved must be a boolean"
            })),
        )
            .into_response();
    };
    if state
        .run_manager
        .get_run_for_context(&user, &run_id)
        .await
        .is_none()
    {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "No pending approval found for run",
                "run_id": run_id
            })),
        )
            .into_response();
    }
    let resolved = state
        .run_manager
        .resolve_approval_request(&run_id, Some(approval_id), approved)
        .await;
    if resolved {
        info!(
            name: "approval.resolved",
            run_id = %run_id,
            approved,
            "Tool-call approval resolved"
        );
        Json(serde_json::json!({
            "ok": true,
            "run_id": run_id,
            "approved": approved,
            "decision": if approved { "allow" } else { "deny" }
        }))
        .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "No pending approval found for run",
                "run_id": run_id
            })),
        )
            .into_response()
    }
}

async fn resolve_effective_resilience_policy(
    state: &AppState,
    agent_id: &str,
) -> (ResiliencePolicy, PolicySource) {
    crate::uar::settings::persisted_resilience::resolve_persisted_resilience_policy(
        &ResiliencePolicy::from(&state.config.resilience),
        state.settings_manager.as_deref(),
        agent_id,
    )
    .await
}

// ─────────────────────────────────────────────────────────────────────────────
// API Handlers
// ─────────────────────────────────────────────────────────────────────────────

// Removed index_handler and about_handler - now serving static HTML files

/// Liveness probe — lightweight, no dependency checks.
/// Returns 200 if the process can serve HTTP.
pub(crate) async fn liveness_handler() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// Serves an RFC 9116 `security.txt` at `GET /.well-known/security.txt`,
/// mirroring the reporting channel and disclosure SLA already documented in
/// `SECURITY.md`. Points at GitHub's private vulnerability reporting (the
/// project's actual reporting mechanism) rather than an email/PGP key, since
/// that is what this project actually uses.
pub(crate) async fn security_txt_handler()
-> ([(axum::http::HeaderName, &'static str); 1], &'static str) {
    // `Expires` per RFC 9116 SHOULD be no more than a year out; rotate this
    // value at least annually (operator task) — it does not update itself.
    const BODY: &str = "\
Contact: https://github.com/Prometheus-AGS/universal-agent-runtime/security/advisories/new
Expires: 2027-07-14T00:00:00.000Z
Preferred-Languages: en
Canonical: https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/SECURITY.md
Policy: https://github.com/Prometheus-AGS/universal-agent-runtime/blob/main/SECURITY.md
";
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        BODY,
    )
}

/// Serves the canonical JSON Schema for `AppConfig` — see
/// [`crate::config::AppConfig::json_schema`].
pub(crate) async fn uar_config_schema_handler() -> Json<Value> {
    Json(crate::config::AppConfig::json_schema())
}

/// Trigger an explicit configuration reload. Requires the `X-UAR-Admin-Key`
/// header when `security.settings_mutation_auth_required` is enabled.
async fn uar_config_reload_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let supplied_admin_key = headers
        .get("x-uar-admin-key")
        .and_then(|value| value.to_str().ok());
    if state.config.security.settings_mutation_auth_required
        && !crate::config::secret_value_matches(
            &state.config.security.settings_admin_key,
            supplied_admin_key,
        )
    {
        return Err(StatusCode::FORBIDDEN);
    }

    match state.config_manager.reload_from_host().await {
        Ok(()) => Ok(Json(crate::config::AppConfig::json_schema())),
        Err(e) => {
            tracing::error!(name: "config.reload.endpoint_failed", reason = ?e.warning(), "Config reload endpoint failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn uar_config_reload_status_handler(State(state): State<AppState>) -> Json<Value> {
    Json(serde_json::json!({ "warning": state.config_manager.reload_warning() }))
}

/// Durable persistence capabilities of the active store and where memory lives,
/// so an operator can see which features a deployment refuses with
/// `capability_unsupported` before calling them.
pub(crate) async fn persistence_capabilities_handler(State(state): State<AppState>) -> Json<Value> {
    let backend = state.config.persistence.provider.as_str();
    let capabilities = state
        .persistence
        .as_ref()
        .map_or(Value::Null, |persistence| persistence.capability_matrix());
    // The memory service keeps its own SurrealDB store, independent of persistence.
    let memory = match &state.memory_service {
        Some(_) => json!({"enabled": true, "store": "memory_service_surrealdb"}),
        None => json!({"enabled": false, "store": Value::Null}),
    };
    Json(json!({
        "persistence": {"backend": backend, "capabilities": capabilities},
        "memory": memory,
    }))
}

/// Readiness probe — verifies core dependencies are operational.
/// Returns 200 if all configured dependencies are reachable, 503 otherwise.
///
/// `persistence` names the configured backend. The legacy `postgres` key is
/// kept only for a PostgreSQL backend. A failure's cause is logged, never
/// returned, because it can carry internal endpoint detail.
pub(crate) async fn readiness_handler(State(state): State<AppState>) -> Response {
    let mut checks = serde_json::Map::new();
    let mut all_ok = true;

    // Check the configured persistence backend with a lightweight read.
    let backend = state.config.persistence.provider.as_str();
    let persistence_status = match &state.persistence {
        Some(p) => match p.list_skills().await {
            Ok(_) => "ok",
            Err(error) => {
                tracing::warn!(name: "readiness.persistence_failed", backend, error = %error,
                    "Readiness persistence check failed");
                all_ok = false;
                "failed"
            }
        },
        None => "not_configured",
    };
    checks.insert(
        "persistence".into(),
        json!({"backend": backend, "status": persistence_status}),
    );
    // Startup routes every provider other than memory and Surreal to PostgreSQL.
    if !matches!(backend, "memory" | "surreal" | "surrealdb") {
        checks.insert("postgres".into(), json!(persistence_status));
    }

    // Check SurrealDB via memory service
    match &state.memory_service {
        Some(_svc) => {
            // Memory service is initialized and connected
            checks.insert("surrealdb".into(), json!("ok"));
        }
        None => {
            checks.insert("surrealdb".into(), json!("not_configured"));
        }
    }

    // Check MCP registry — verify at least the registry is initialized
    let tool_count = state.mcp.tools().len();
    checks.insert("mcp".into(), json!({"status": "ok", "tools": tool_count}));

    let status_text = if all_ok { "ready" } else { "not_ready" };
    let status_code = if all_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status_code,
        Json(json!({
            "status": status_text,
            "checks": checks
        })),
    )
        .into_response()
}

fn should_apply_request_timeout(path: &str) -> bool {
    if ((path.starts_with("/api/uar/knowledge-bases/") || path.starts_with("/api/knowledge/"))
        && path.ends_with("/ingestion/events"))
        || (path.starts_with("/api/v1/collaboration/team-instances/")
            && path.ends_with("/run-registration"))
    {
        return false;
    }
    !matches!(
        path,
        "/api/chat/completion" | "/v1/chat/completions" | "/v1/messages"
    )
}

#[derive(Debug, Deserialize)]
struct GenerateTitleRequest {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    assistant_message: Option<String>,
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title_from_text(input: &str) -> String {
    let normalized = collapse_whitespace(input);
    if normalized.is_empty() {
        return "New Conversation".to_string();
    }

    let mut words = normalized.split(' ').take(8).collect::<Vec<_>>().join(" ");
    if words.len() > 64 {
        words.truncate(64);
        words = words.trim_end().to_string();
    }
    words
}

async fn api_generate_title(Json(req): Json<GenerateTitleRequest>) -> Response {
    let seed = req
        .message
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| {
            req.assistant_message
                .as_deref()
                .filter(|m| !m.trim().is_empty())
        })
        .unwrap_or("New Conversation");

    let title = title_from_text(seed);
    Json(json!({ "title": title })).into_response()
}

/// GET /api/models
///
/// Returns the bundled catalog merged with configured providers and served aliases.
/// `configured` and `enabled` reflect registry bindings, not a successful inference
/// or the presence of an API key (local providers may not require one).
///
/// Response shape:
/// ```json
/// {
///   "<provider_id>": {
///     "display_name": "OpenAI",
///     "base_url": "https://api.openai.com/v1",
///     "configured": true,
///     "models": {
///       "<model_id>": {
///         "name": "GPT-4o",
///         "limit": { "context": 128000, "input": 128000, "output": 16384 },
///         "cost": { "input": 2.50, "output": 10.00 },
///         "modalities": { "input": ["text", "image"], "output": ["text"] },
///         "tool_call": true,
///         "reasoning": false,
///         "benchmarks": [
///           { "benchmark": "swe-bench-verified", "dimension": "coding", "score": 74.9,
///             "source_url": "...", "retrieved_date": "2026-06-01" }
///         ]
///       }
///     }
///   }
/// }
/// ```
async fn api_models(State(state): State<AppState>) -> Response {
    let catalog = crate::llm::ModelCatalog::global();
    let configured_providers = state
        .provider_registry
        .list()
        .await
        .into_iter()
        .map(|provider| (provider.id.clone(), provider))
        .collect::<std::collections::HashMap<_, _>>();

    let mut root = serde_json::Map::new();

    for provider in catalog.all_providers() {
        let mut models = serde_json::Map::new();
        for model in &provider.models {
            let enabled = configured_providers
                .get(&provider.id)
                .filter(|configured| configured.enabled)
                .and_then(|configured| {
                    configured
                        .models
                        .iter()
                        .find(|configured_model| configured_model.id == model.id)
                })
                .is_some_and(|configured_model| configured_model.enabled);
            let input_cost = model.cost.as_ref().map(|c| c.input).unwrap_or(0.0);
            let output_cost = model.cost.as_ref().map(|c| c.output).unwrap_or(0.0);
            let context = if model.limits.context_window > 0 {
                model.limits.context_window
            } else {
                128_000
            };
            let max_output = if model.limits.max_output > 0 {
                model.limits.max_output
            } else {
                4_096
            };

            // CH-10: sourced benchmark scores (CH-09), for the model-comparison
            // dashboard's side-by-side benchmark columns. Empty for the (common)
            // case where a model has no curated benchmark data.
            let benchmarks: Vec<Value> =
                crate::llm::benchmarks::scores_for(&format!("{}/{}", provider.id, model.id))
                    .iter()
                    .map(|s| {
                        json!({
                            "benchmark": s.benchmark,
                            "dimension": s.dimension,
                            "score": s.score,
                            "source_url": s.source_url,
                            "retrieved_date": s.retrieved_date
                        })
                    })
                    .collect();

            models.insert(
                model.id.clone(),
                json!({
                    "name": model.name,
                    "family": model.family,
                    "limit": {
                        "context": context,
                        "input": context,
                        "output": max_output
                    },
                    "cost": {
                        "input": input_cost,
                        "output": output_cost
                    },
                    "modalities": {
                        "input": model.modalities.input,
                        "output": model.modalities.output
                    },
                    "tool_call": model.capabilities.tool_call,
                    "reasoning": model.capabilities.reasoning,
                    "structured_output": model.capabilities.structured_output,
                    "streaming": model.capabilities.streaming,
                    "open_weights": model.open_weights,
                    "enabled": enabled,
                    "benchmarks": benchmarks
                }),
            );
        }

        root.insert(
            provider.id.clone(),
            json!({
                "display_name": provider.display_name,
                "base_url": provider.base_url,
                "configured": configured_providers.get(&provider.id).is_some_and(|configured| configured.enabled),
                "models": models
            }),
        );
    }

    // Runtime bindings include gateway aliases and custom providers absent from the bundled catalog.
    for provider in configured_providers.values() {
        let mut models = root
            .get(&provider.id)
            .and_then(|entry| entry.get("models"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for model in &provider.models {
            let mut projected = models.remove(&model.id).unwrap_or_else(|| {
                let price = model.pricing_identity.as_ref().and_then(|identity| {
                    catalog.model(&identity.provider_id, &identity.model_id)
                        .and_then(|entry| entry.cost.as_ref())
                });
                json!({
                    "name": model.id,
                    "limit": { "context": null, "input": null, "output": null },
                    "cost": price.map(|price| json!({ "input": price.input, "output": price.output })),
                    "benchmarks": []
                })
            });
            if let Some(name) = &model.display_name {
                projected["name"] = json!(name);
            }
            if let Some(context) = model.context_window {
                projected["limit"]["context"] = json!(context);
                projected["limit"]["input"] = json!(context);
            }
            if let Some(output) = model.max_output_tokens {
                projected["limit"]["output"] = json!(output);
            }
            projected["enabled"] = json!(provider.enabled && model.enabled);
            projected["tool_call"] = json!(model.supports_tools);
            projected["reasoning"] = json!(model.supports_reasoning);
            projected["structured_output"] = json!(model.supports_structured_output);
            projected["streaming"] = json!(model.supports_streaming);
            projected["modalities"] = json!({
                "input": if model.supports_vision { vec!["text", "image"] } else { vec!["text"] },
                "output": ["text"]
            });
            models.insert(model.id.clone(), projected);
        }
        root.insert(
            provider.id.clone(),
            json!({
                "display_name": provider.display_name,
                "base_url": provider.base_url,
                "configured": provider.enabled,
                "models": models
            }),
        );
    }

    Json(Value::Object(root)).into_response()
}

/// GET /api/catalog
///
/// Returns a lightweight summary of all providers known by the compile-time
/// `ModelCatalog` — no API keys exposed, suitable for the admin UI discovery page.
async fn api_catalog(State(state): State<AppState>) -> Response {
    let catalog = crate::llm::ModelCatalog::global();
    // "Configured" means: (1) enabled in the registry AND (2) has a usable API
    // key. A provider that is enabled but has no key will show as
    // `credential-blocked`, not `configured`, to prevent false positives.
    let configured_ids: std::collections::HashSet<String> = state
        .provider_registry
        .list()
        .await
        .into_iter()
        .filter(|p| p.enabled && p.api_key.as_deref().map_or(false, |k| !k.trim().is_empty()))
        .map(|p| p.id)
        .collect();

    let providers: Vec<Value> = catalog
        .all_providers()
        .iter()
        .map(|p| {
            let env_var = p.auth.as_ref().and_then(|a| a.env_var.clone());
            let configured = configured_ids.contains(&p.id);
            let (status, status_detail) =
                provider_catalog_status(&p.id, configured, env_var.as_deref());
            json!({
                "id": p.id,
                "display_name": p.display_name,
                "base_url": p.base_url,
                "model_count": p.models.len(),
                "configured": configured,
                "auth_env_var": env_var,
                "status": status,
                "status_detail": status_detail,
                "endpoints": p.endpoints,
            })
        })
        .collect();

    Json(json!({
        "provider_count": catalog.provider_count(),
        "model_count": catalog.model_count(),
        "providers": providers
    }))
    .into_response()
}

fn provider_catalog_status(
    provider_id: &str,
    configured: bool,
    auth_env_var: Option<&str>,
) -> (&'static str, String) {
    if configured {
        return (
            "configured",
            format!("{provider_id} is configured and enabled in the provider registry."),
        );
    }

    if let Some(env_var) = auth_env_var.filter(|v| !v.trim().is_empty()) {
        return (
            "credential-blocked",
            format!("{provider_id} requires a configured credential such as {env_var}."),
        );
    }

    (
        "available",
        format!("{provider_id} is available in the catalog but is not configured."),
    )
}

/// POST /api/uar/route
///
/// Selects the best available model based on capability requirements.
///
/// Request body (all optional):
/// ```json
/// {
///   "needs_tools": true,
///   "needs_reasoning": false,
///   "needs_vision": false,
///   "needs_structured_output": false,
///   "min_context": 32000,
///   "max_cost_per_1m_input": 5.0,
///   "preferred_provider": "openai"
/// }
/// ```
///
/// Response:
/// ```json
/// { "model": "openai/gpt-4o" }
/// ```
/// or `404` if no suitable model is available.
async fn api_route_model(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> Response {
    use crate::llm::router::RouteRequirements;

    let requirements: RouteRequirements = match serde_json::from_value(req) {
        Ok(requirements) => requirements,
        Err(_) => {
            return openai_error_response(
                StatusCode::BAD_REQUEST,
                "Routing requirements must use their declared boolean, integer, number and string types",
                Some("invalid_route_requirements"),
            );
        }
    };
    if requirements
        .max_cost_per_1m_input
        .is_some_and(|cost| !cost.is_finite() || cost < 0.0)
    {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "Routing cost ceiling must be a finite nonnegative number",
            Some("invalid_route_requirements"),
        );
    }

    match state.model_router.route(&requirements).await {
        Some(model) => Json(json!({ "model": model })).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "No suitable model found" })),
        )
            .into_response(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// OpenAI-Compatible /v1/models Endpoints
// ─────────────────────────────────────────────────────────────────────────────

/// GET /v1/models — list available models in OpenAI API format.
pub(crate) async fn api_v1_models(
    State(state): State<AppState>,
    axum::extract::Extension(user): axum::extract::Extension<uar::security::claims::UserContext>,
    headers: HeaderMap,
) -> Response {
    match uar::api::targets::catalog(&state, &user, &headers).await {
        Ok(models) => Json(json!({"object":"list","data":models})).into_response(),
        Err(message) => openai_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &message,
            Some("target_catalog_unavailable"),
        ),
    }
}

async fn api_v1_model_detail(
    State(state): State<AppState>,
    axum::extract::Extension(user): axum::extract::Extension<uar::security::claims::UserContext>,
    headers: HeaderMap,
    axum::extract::Path(model_id): axum::extract::Path<String>,
) -> Response {
    match uar::api::targets::catalog(&state, &user, &headers).await {
        Ok(models) => match models
            .into_iter()
            .find(|row| row["id"].as_str() == Some(model_id.as_str()))
        {
            Some(model) => Json(model).into_response(),
            None => openai_error_response(
                StatusCode::NOT_FOUND,
                "Target is not installed or verified for this caller and workspace",
                Some("model_not_found"),
            ),
        },
        Err(message) => openai_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &message,
            Some("target_catalog_unavailable"),
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Prometheus Metrics Endpoint
// ─────────────────────────────────────────────────────────────────────────────

/// GET /metrics — Prometheus text exposition format.
#[cfg(feature = "telemetry")]
pub(crate) async fn api_metrics() -> Response {
    let Some(handle) = crate::uar::telemetry::metrics::scrape_handle() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "code": "telemetry_scrape_unavailable",
                "metrics_status": crate::uar::telemetry::metrics::status().as_str(),
                "message": "UAR does not own an available metrics export; use the host exporter when host-owned"
            })),
        )
            .into_response();
    };
    let output = handle.render();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        output,
    )
        .into_response()
}

#[cfg(not(feature = "telemetry"))]
pub(crate) async fn api_metrics() -> Response {
    (
        StatusCode::NOT_FOUND,
        "telemetry capability is not compiled",
    )
        .into_response()
}

// ─────────────────────────────────────────────────────────────────────────────
// MCP Health Endpoint
// ─────────────────────────────────────────────────────────────────────────────

/// GET /api/uar/mcp/health — returns health status of all configured MCP servers.
pub(crate) async fn api_mcp_health(State(state): State<AppState>) -> Json<Value> {
    let tools = state.mcp.tools();
    let tool_count = tools.len();

    // Group tools by server namespace
    let mut servers: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (namespaced_name, _tool) in tools {
        // Namespace format: server__tool
        if let Some(server) = namespaced_name.split("__").next() {
            *servers.entry(server.to_string()).or_insert(0) += 1;
        }
    }

    let server_list: Vec<Value> = servers
        .iter()
        .map(|(name, count)| {
            json!({
                "name": name,
                "status": "connected",
                "tool_count": count,
            })
        })
        .collect();

    Json(json!({
        "total_tools": tool_count,
        "servers": server_list,
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// Context Stats Endpoint
// ─────────────────────────────────────────────────────────────────────────────

/// GET /api/uar/sessions/{id}/context-stats — returns context window usage for a session.
async fn api_context_stats(
    State(state): State<AppState>,
    axum::Extension(user_ctx): axum::Extension<UserContext>,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Response {
    let Ok(owner_key) = user_ctx.session_owner_key() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let session = state.sessions.get_for_user(&session_id, &owner_key);
    match session {
        Some(s) => {
            let messages = s.messages();
            let token_count =
                crate::uar::runtime::context::token_service::TokenService::estimate_messages(
                    &messages,
                );
            let model_limit: usize = 128_000; // Default; could be resolved from model catalog
            let threshold = 0.85_f32;

            Json(json!({
                "session_id": session_id,
                "tokens_used": token_count,
                "tokens_limit": model_limit,
                "utilization": token_count as f64 / model_limit as f64,
                "threshold": threshold,
                "strategy": "SlidingWindow",
                "message_count": messages.len(),
            }))
            .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Session not found"})),
        )
            .into_response(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Skills Reload Endpoint
// ─────────────────────────────────────────────────────────────────────────────

/// POST /api/uar/skills/reload — manually trigger skill registry reload.
async fn api_skills_reload(State(state): State<AppState>) -> Json<Value> {
    // Trigger a refresh from all storage providers
    let count = match state.skill_service.refresh().await {
        Ok(skills) => skills.len(),
        Err(_) => state.skill_service.get_skills().await.len(),
    };
    Json(json!({
        "status": "reloaded",
        "skill_count": count,
    }))
}

async fn legacy_chat_route_disabled() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "message": "Legacy route disabled. Use POST /api/chat/completion",
                "type": "invalid_request_error",
                "code": "legacy_route_disabled"
            }
        })),
    )
        .into_response()
}

async fn legacy_sessions_route_disabled() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "message": "Session history route disabled. Reuse X-UAR-Session-ID with POST /api/chat/completion",
                "type": "invalid_request_error",
                "code": "legacy_route_disabled"
            }
        })),
    )
        .into_response()
}

/// Serves `static/index.html` for SPA client-side routes that need to survive
/// a hard-refresh or direct-URL navigation. The file is read fresh each call so
/// that a rolling update swaps content without a server restart.
/// Resolves the directory containing the built React SPA. Checked in order:
/// 1. `UAR_STATIC_DIR` environment variable.
/// 2. `./static` relative to the current working directory (dev/repo runs).
/// 3. `~/.uar/static` (the canonical location for installed binaries).
fn resolve_static_dir() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("UAR_STATIC_DIR") {
        let pb = std::path::PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    let cwd = std::path::PathBuf::from("static");
    if cwd.exists() {
        return cwd;
    }
    if let Some(home) = dirs::home_dir() {
        let pb = home.join(".uar").join("static");
        if pb.exists() {
            return pb;
        }
    }
    cwd
}

async fn spa_index_handler() -> Response {
    let index = resolve_static_dir().join("index.html");
    match tokio::fs::read(&index).await {
        Ok(bytes) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            bytes,
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Frontend assets not found. The server may still be starting up.",
        )
            .into_response(),
    }
}

async fn api_route_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "message": "API route not found",
                "type": "invalid_request_error",
                "code": "api_route_not_found"
            }
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct AnthropicMessagesRequest {
    #[serde(default)]
    model: String,
    #[serde(default)]
    messages: Vec<AnthropicMessageInput>,
    #[serde(default)]
    system: Option<AnthropicSystemInput>,
    #[serde(default)]
    tools: Vec<AnthropicToolInput>,
    /// SDK-required generation ceiling; intersects authorized host limits.
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    tool_choice: Option<AnthropicToolChoiceInput>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    stream: bool,
    /// Optional UAR conversation whose persisted policy should apply.
    #[serde(default)]
    session_id: Option<String>,
    /// Optional registered-agent id whose prompt binds to this turn.
    ///
    /// Plain registry ids resolve through the agent store; when the request
    /// omits one, the persisted conversation policy's `agent_id` applies.
    /// Bound `uar:agent:*` targets are rejected on this route because they
    /// require the workspace-verified bound-target path used by chat
    /// completions. When nothing is selected the turn stays unbound; there is
    /// no implicit default agent.
    #[serde(default)]
    agent_id: Option<String>,
    /// Per-request prompt-caching override.
    ///
    /// When `true`, the UAR automatically injects `cache_control: {type: ephemeral}`
    /// into the last system block and the last human-turn content block before
    /// forwarding to Anthropic.
    #[serde(default)]
    prompt_caching_enabled: Option<bool>,
    #[serde(flatten)]
    _extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum AnthropicToolChoiceInput {
    Auto {
        #[serde(default)]
        disable_parallel_tool_use: Option<bool>,
    },
    None,
    Any {
        #[serde(default)]
        disable_parallel_tool_use: Option<bool>,
    },
    Tool {
        name: String,
        #[serde(default)]
        disable_parallel_tool_use: Option<bool>,
    },
}

impl AnthropicToolChoiceInput {
    fn normalize(&self) -> (crate::llm::ToolChoice, Option<bool>) {
        match self {
            Self::Auto {
                disable_parallel_tool_use,
            } => (
                crate::llm::ToolChoice::Auto,
                disable_parallel_tool_use.map(|disabled| !disabled),
            ),
            Self::None => (crate::llm::ToolChoice::None, None),
            Self::Any {
                disable_parallel_tool_use,
            } => (
                crate::llm::ToolChoice::Required,
                disable_parallel_tool_use.map(|disabled| !disabled),
            ),
            Self::Tool {
                name,
                disable_parallel_tool_use,
            } => (
                crate::llm::ToolChoice::Named(name.clone()),
                disable_parallel_tool_use.map(|disabled| !disabled),
            ),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct AnthropicMessageInput {
    role: String,
    #[serde(default)]
    content: AnthropicContentInput,
    #[serde(flatten)]
    _extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(untagged)]
enum AnthropicContentInput {
    Text(String),
    #[default]
    Empty,
    Blocks(Vec<AnthropicContentBlockInput>),
}

#[derive(Debug, Clone, Deserialize, Default)]
struct AnthropicContentBlockInput {
    #[serde(rename = "type", default)]
    block_type: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    source: Option<Value>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(flatten)]
    _extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(untagged)]
enum AnthropicSystemInput {
    Text(String),
    Blocks(Vec<AnthropicContentBlockInput>),
    #[default]
    Empty,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct AnthropicToolInput {
    #[serde(default)]
    strict: Option<bool>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    input_schema: Option<Value>,
    #[serde(flatten)]
    _extra: HashMap<String, Value>,
}

/// Extract text content from an Anthropic user message for guardrail screening.
fn extract_anthropic_user_text(msg: &AnthropicMessageInput) -> Option<String> {
    match &msg.content {
        AnthropicContentInput::Text(s) if !s.trim().is_empty() => Some(s.clone()),
        AnthropicContentInput::Blocks(blocks) => {
            let mut text = String::new();
            for block in blocks {
                if block.block_type == "text" {
                    if let Some(t) = &block.text {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(t);
                    }
                }
            }
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Default)]
struct AnthropicUsage {
    input_tokens: u32,
    output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation_input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read_input_tokens: Option<u32>,
    #[serde(skip)]
    input_tokens_available: bool,
    #[serde(skip)]
    output_tokens_available: bool,
}

impl AnthropicUsage {
    fn from_reported(
        input: Option<u32>,
        output: Option<u32>,
        read: Option<u32>,
        creation: Option<u32>,
        uncached_input: Option<u32>,
    ) -> Self {
        // An absent aggregate cache counter is not measured zero. Native
        // providers can independently prove uncached input; otherwise only a
        // complete checked split (or a measured total of zero) can derive it.
        let known_cache = read.unwrap_or(0).checked_add(creation.unwrap_or(0));
        let complete_cache = read.zip(creation).and_then(|(read, creation)| read.checked_add(creation));
        let evidence_valid = match (input, uncached_input, known_cache, complete_cache) {
            (Some(total), Some(uncached), _, Some(cache)) => uncached.checked_add(cache) == Some(total),
            (Some(total), Some(uncached), Some(known), None) => {
                uncached.checked_add(known).is_some_and(|count| count <= total)
            }
            _ => true,
        };
        let breakdown_valid = known_cache.is_some()
            && input.zip(known_cache).is_none_or(|(total, known)| known <= total)
            && evidence_valid;
        let uncached = if breakdown_valid {
            uncached_input
                .or_else(|| input.zip(complete_cache).and_then(|(input, cache)| input.checked_sub(cache)))
                .or_else(|| (input == Some(0)).then_some(0))
        } else {
            None
        };
        Self {
            input_tokens: uncached.unwrap_or(0),
            output_tokens: output.unwrap_or(0),
            input_tokens_available: uncached.is_some(),
            output_tokens_available: output.is_some(),
            cache_read_input_tokens: if breakdown_valid { read } else { None },
            cache_creation_input_tokens: if breakdown_valid { creation } else { None },
        }
    }

    fn availability(&self) -> Value {
        let counter = |available| {
            json!({"available":available,
            "source":if available { "provider_reported" } else { "unavailable" }})
        };
        json!({"input_tokens":counter(self.input_tokens_available), "output_tokens":counter(self.output_tokens_available)})
    }
}

fn provider_anthropic_usage(
    prompt_tokens: u32,
    completion_tokens: u32,
    cached_tokens: Option<u32>,
    cache_creation_tokens: Option<u32>,
    uncached_input_tokens: Option<u32>,
) -> AnthropicUsage {
    AnthropicUsage::from_reported(
        Some(prompt_tokens),
        Some(completion_tokens),
        cached_tokens,
        cache_creation_tokens,
        uncached_input_tokens,
    )
}

fn finalized_anthropic_usage(
    provider_usage: Option<AnthropicUsage>,
    _estimated_output_tokens: u32,
) -> AnthropicUsage {
    provider_usage.unwrap_or_default()
}

#[derive(Debug, Clone)]
enum ActiveAnthropicBlock {
    Text { index: usize },
    Tool { index: usize, call_index: usize },
}

#[derive(Debug, Clone)]
struct ToolTrack {
    index: usize,
    id: String,
    name: String,
    input_json: String,
    sent_json: String,
    started: bool,
}

fn anthropic_error_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": message
            }
        })),
    )
        .into_response()
}

// ── Persistence info + sync stream endpoints ─────────────────────────────

/// Authoritative owner-scoped input for thread snapshot reconciliation.
async fn owner_sessions_snapshot(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<UserContext>,
) -> Response {
    let Ok(owner) = user.session_owner_key() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(store) = state.persistence.as_ref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let snapshot = async {
        let sessions = store.list_sessions(&owner).await?;
        uar::api::chat_turns::public_sessions_snapshot(&state, &user, &sessions).await
    };
    match snapshot.await {
        Ok(response) => response,
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "owner_session_snapshot_unavailable"})),
        )
            .into_response(),
    }
}

/// GET /api/config/persistence — returns the configured persistence provider info.
async fn persistence_info_handler(State(state): State<AppState>) -> impl IntoResponse {
    let config = &state.config.persistence;
    use uar::persistence::providers::surreal::SurrealEndpoint;
    let endpoint = SurrealEndpoint::parse(&config.database_url);
    let mode = if endpoint.is_remote() {
        "remote"
    } else {
        "embedded"
    };
    let mut label = endpoint.connection_string();
    if endpoint.is_remote() {
        if let Ok(mut url) = url::Url::parse(&label) {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            label = url.to_string();
        }
    }
    Json(json!({
        "provider": config.provider,
        "mode": mode,
        "database_url": label,
    }))
}

/// GET /api/uar/sync/stream — invalidations from the owned database subscriptions.
/// Caller-scoped snapshots use the existing domain read routes.
async fn sync_stream_handler(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<UserContext>,
) -> Response {
    if user.session_owner_key().is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    use uar::persistence::providers::surreal::SurrealEndpoint;
    if SurrealEndpoint::parse(&state.config.persistence.database_url).is_remote() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(bus) = state.live_bus.as_ref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut streams: Vec<
        Pin<Box<dyn futures::Stream<Item = Result<Event, std::convert::Infallible>> + Send>>,
    > = Vec::new();
    for &topic in uar::realtime::EntityTopic::ALL {
        if !topic.is_public() {
            continue;
        }
        if let Some(receiver) = bus.subscribe(topic) {
            let initial = bus.topic_state(topic);
            let stream = async_stream::stream! {
                let reset = |reason: &str, generation: Option<u64>, ready: Option<bool>| {
                    Event::default().event("reset").data(json!({
                        "version": 1, "topic": topic.as_str(), "table": topic.table(),
                        "generation": generation, "ready": ready, "reason": reason,
                        "requires_snapshot": true,
                    }).to_string())
                };
                yield Ok(reset("subscription_established", initial.as_ref().map(|s| s.generation), initial.as_ref().map(|s| s.ready)));
                let mut receiver = receiver;
                loop {
                    match receiver.recv().await {
                        Ok(event) => yield Ok(reset("committed_change",
                            event.data.get("generation").and_then(Value::as_u64),
                            event.data.get("ready").and_then(Value::as_bool))),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            yield Ok(reset("consumer_lagged", None, None));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            yield Ok(reset("subscription_closed", None, Some(false)));
                            break;
                        }
                    }
                }
            };
            streams.push(Box::pin(stream));
        }
    }
    Sse::new(futures::stream::select_all(streams))
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn anthropic_sse_event(name: &str, payload: Value) -> Event {
    let data = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    Event::default().event(name).data(data)
}

fn ensure_toolu_id(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return format!("toolu_{}", Uuid::new_v4().simple());
    }
    if trimmed.starts_with("toolu_") || trimmed.starts_with("uar_client_") {
        trimmed.to_string()
    } else {
        format!("toolu_{trimmed}")
    }
}

fn estimate_tokens(text: &str) -> u32 {
    crate::uar::runtime::context::token_service::TokenService::estimate_string(text)
        .min(u32::MAX as usize) as u32
}

fn content_blocks(content: &AnthropicContentInput) -> Vec<AnthropicContentBlockInput> {
    match content {
        AnthropicContentInput::Text(text) => vec![AnthropicContentBlockInput {
            block_type: "text".to_string(),
            text: Some(text.clone()),
            ..AnthropicContentBlockInput::default()
        }],
        AnthropicContentInput::Blocks(blocks) => blocks.clone(),
        AnthropicContentInput::Empty => Vec::new(),
    }
}

fn system_blocks(system: &AnthropicSystemInput) -> Vec<AnthropicContentBlockInput> {
    match system {
        AnthropicSystemInput::Text(text) => vec![AnthropicContentBlockInput {
            block_type: "text".to_string(),
            text: Some(text.clone()),
            ..AnthropicContentBlockInput::default()
        }],
        AnthropicSystemInput::Blocks(blocks) => blocks.clone(),
        AnthropicSystemInput::Empty => Vec::new(),
    }
}

fn tool_result_text(block: &AnthropicContentBlockInput) -> String {
    let Some(content) = &block.content else {
        return String::new();
    };

    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut text = String::new();
            for part in parts {
                if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(part_text);
                } else if let Some(part_str) = part.as_str() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(part_str);
                }
            }
            if text.is_empty() {
                content.to_string()
            } else {
                text
            }
        }
        _ => content.to_string(),
    }
}

fn anthropic_image_to_openai_part(block: &AnthropicContentBlockInput) -> Option<Value> {
    let source = block.source.as_ref()?;
    let source_type = source
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let url = if source_type == "base64" {
        let media = source
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("image/png");
        let data = source.get("data").and_then(Value::as_str)?;
        format!("data:{media};base64,{data}")
    } else {
        source
            .get("url")
            .and_then(Value::as_str)
            .map(ToString::to_string)?
    };

    Some(json!({
        "type": "image_url",
        "image_url": {
            "url": url,
            "detail": "auto"
        }
    }))
}

/// Admit actual image bytes before the lossy compatibility converter can run.
/// Unsupported blocks and image-bearing tool results must never become a
/// successful text-only request or descriptive JSON in place of an image.
async fn validate_anthropic_content(req: &AnthropicMessagesRequest) -> Result<(), Response> {
    use crate::llm::inline_image::{
        MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES, validate_inline_image,
    };
    let invalid = || {
        anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "Unsupported or malformed Messages content block",
        )
    };
    if let Some(AnthropicSystemInput::Blocks(blocks)) = &req.system {
        if blocks.iter().any(|block| {
            block.block_type != "text"
                || block.text.is_none()
                || !block._extra.is_empty()
                || block.source.is_some()
                || block.content.is_some()
                || block.input.is_some()
        }) {
            return Err(invalid());
        }
    }
    let mut images = Vec::new();
    let mut encoded_bytes = 0usize;
    for message in &req.messages {
        if !message._extra.is_empty()
            || !matches!(message.role.as_str(), "user" | "assistant" | "system")
        {
            return Err(invalid());
        }
        let AnthropicContentInput::Blocks(blocks) = &message.content else {
            continue;
        };
        for block in blocks {
            if !block._extra.is_empty() {
                return Err(invalid());
            }
            match block.block_type.as_str() {
                "text"
                    if block.text.is_some()
                        && block.source.is_none()
                        && block.id.is_none()
                        && block.name.is_none()
                        && block.input.is_none()
                        && block.content.is_none()
                        && block.tool_use_id.is_none() => {}
                "tool_use"
                    if message.role == "assistant"
                        && block.source.is_none()
                        && block.text.is_none()
                        && block.content.is_none()
                        && block.tool_use_id.is_none() => {}
                "tool_result"
                    if message.role == "user"
                        && block.source.is_none()
                        && block.text.is_none()
                        && block.id.is_none()
                        && block.name.is_none()
                        && block.input.is_none() =>
                {
                    if block
                        .content
                        .as_ref()
                        .and_then(|content| content.get("type"))
                        .and_then(Value::as_str)
                        .is_some_and(|kind| matches!(kind, "image" | "image_url" | "document"))
                    {
                        return Err(invalid());
                    }
                    if block
                        .content
                        .as_ref()
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts.iter().any(|part| {
                                !part.is_string()
                                    && (part.get("type").and_then(Value::as_str) != Some("text")
                                        || part.get("text").and_then(Value::as_str).is_none()
                                        || part.as_object().is_some_and(|object| {
                                            object
                                                .keys()
                                                .any(|key| !matches!(key.as_str(), "type" | "text"))
                                        }))
                            })
                        })
                    {
                        return Err(invalid());
                    }
                }
                "image"
                    if message.role == "user"
                        && block.text.is_none()
                        && block.id.is_none()
                        && block.name.is_none()
                        && block.input.is_none()
                        && block.content.is_none()
                        && block.tool_use_id.is_none() =>
                {
                    let source = block
                        .source
                        .as_ref()
                        .and_then(Value::as_object)
                        .ok_or_else(&invalid)?;
                    if source.len() != 3
                        || source.get("type").and_then(Value::as_str) != Some("base64")
                        || source
                            .keys()
                            .any(|key| !matches!(key.as_str(), "type" | "media_type" | "data"))
                    {
                        return Err(invalid());
                    }
                    let media = source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .ok_or_else(&invalid)?;
                    let data = source
                        .get("data")
                        .and_then(Value::as_str)
                        .ok_or_else(&invalid)?;
                    let url = format!("data:{media};base64,{data}");
                    encoded_bytes = encoded_bytes.checked_add(url.len()).ok_or_else(&invalid)?;
                    if images.len() >= MAX_INLINE_IMAGES || encoded_bytes > MAX_INLINE_IMAGE_BYTES {
                        return Err(invalid());
                    }
                    images.push(crate::llm::ImageUrl {
                        url,
                        detail: Some("auto".into()),
                    });
                }
                _ => return Err(invalid()),
            }
        }
    }
    for image in images {
        validate_inline_image(&image).await.map_err(|error| {
            let status = if matches!(
                error.code,
                "image_decoder_busy" | "image_decoder_unavailable"
            ) {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            };
            anthropic_error_response(status, error.message)
        })?;
    }
    Ok(())
}

fn flush_user_parts(messages: &mut Vec<Value>, parts: &mut Vec<Value>) {
    if parts.is_empty() {
        return;
    }

    let content = if parts.len() == 1
        && parts[0]
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind == "text")
    {
        parts[0]
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
            .into()
    } else {
        Value::Array(parts.clone())
    };

    messages.push(json!({
        "role": "user",
        "content": content
    }));
    parts.clear();
}

fn convert_anthropic_messages_to_openai(req: &AnthropicMessagesRequest) -> Vec<Value> {
    let mut out = Vec::new();

    if let Some(system) = &req.system {
        for block in system_blocks(system) {
            if block.block_type == "text"
                && let Some(text) = block.text
            {
                out.push(json!({
                    "role": "system",
                    "content": text
                }));
            }
        }
    }

    for message in &req.messages {
        let role = message.role.to_ascii_lowercase();
        let blocks = content_blocks(&message.content);

        if role == "assistant" {
            let mut text = String::new();
            let mut tool_calls = Vec::<Value>::new();

            for block in blocks {
                match block.block_type.as_str() {
                    "text" => {
                        if let Some(part) = block.text
                            && !part.is_empty()
                        {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&part);
                        }
                    }
                    "tool_use" => {
                        let generated_id = format!("toolu_{}", Uuid::new_v4().simple());
                        let call_id =
                            ensure_toolu_id(block.id.as_deref().unwrap_or(generated_id.as_str()));
                        let name = block.name.unwrap_or_else(|| "tool".to_string());
                        let input = block.input.unwrap_or_else(|| json!({}));
                        tool_calls.push(json!({
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": input.to_string()
                            }
                        }));
                    }
                    _ => {}
                }
            }

            if !text.is_empty() || !tool_calls.is_empty() {
                let mut assistant = json!({
                    "role": "assistant",
                    "content": text
                });
                if !tool_calls.is_empty() {
                    assistant["tool_calls"] = Value::Array(tool_calls);
                }
                out.push(assistant);
            }
            continue;
        }

        if role == "user" {
            let mut user_parts = Vec::<Value>::new();

            for block in blocks {
                match block.block_type.as_str() {
                    "text" => {
                        if let Some(text) = block.text {
                            user_parts.push(json!({
                                "type": "text",
                                "text": text
                            }));
                        }
                    }
                    "image" => {
                        if let Some(part) = anthropic_image_to_openai_part(&block) {
                            user_parts.push(part);
                        }
                    }
                    "tool_result" => {
                        flush_user_parts(&mut out, &mut user_parts);
                        out.push(json!({
                            "role": "tool",
                            "tool_call_id": ensure_toolu_id(block.tool_use_id.as_deref().unwrap_or_default()),
                            "content": tool_result_text(&block),
                        }));
                    }
                    _ => {
                        if let Some(text) = block.text {
                            user_parts.push(json!({
                                "type": "text",
                                "text": text
                            }));
                        }
                    }
                }
            }
            flush_user_parts(&mut out, &mut user_parts);
            continue;
        }

        if role == "system" {
            let mut text = String::new();
            for block in blocks {
                if block.block_type == "text"
                    && let Some(part) = block.text
                {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&part);
                }
            }

            if !text.is_empty() {
                out.push(json!({
                    "role": "system",
                    "content": text
                }));
            }
        }
    }

    out
}

fn convert_anthropic_tools_to_openai(tools: &[AnthropicToolInput]) -> Vec<Value> {
    tools.iter().map(|tool| {
        let mut function = json!({
            "name": tool.name,
            "parameters": tool.input_schema.clone().unwrap_or_else(|| json!({"type":"object","properties":{}})),
        });
        if let Some(description) = &tool.description { function["description"] = json!(description); }
        if let Some(strict) = tool.strict { function["strict"] = json!(strict); }
        json!({"type":"function","function":function})
    }).collect()
}

async fn resolve_anthropic_model(
    state: &AppState,
    requested_model: &str,
) -> Result<ResolvedModel, Response> {
    let requested_model = requested_model.trim();
    let (provider_id, mut model_id) =
        if let Some((provider, model)) = requested_model.split_once('/') {
            if provider.trim().is_empty()
                || model.trim().is_empty()
                || state.provider_registry.get(provider.trim()).await.is_none()
            {
                return Err(anthropic_error_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Select a configured provider and explicit model",
                ));
            }
            (provider.trim().to_owned(), model.trim().to_owned())
        } else {
            let provider = state.provider_registry.default_id().await.ok_or_else(|| {
                anthropic_error_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Select a default provider and model in settings",
                )
            })?;
            (provider, requested_model.to_owned())
        };

    if model_id.is_empty()
        && let Some(provider) = state.provider_registry.get(&provider_id).await
    {
        if let Some(default_model) = provider.default_model {
            model_id = default_model.trim().to_owned();
        }
    }

    if model_id.is_empty() {
        return Err(anthropic_error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Select an explicit model in the request or provider settings",
        ));
    }

    Ok(ResolvedModel {
        provider_id,
        model_id,
    })
}

/// Resolve one direct HTTP model operation under the same host source policy
/// as managed runs, before a provider constructor can inspect ambient keys.
async fn authorized_http_model(
    state: &AppState,
    user: Option<&UserContext>,
    provider: &str,
    model: &str,
    session_id: Option<&str>,
) -> Result<crate::config::LlmConfig, (StatusCode, &'static str)> {
    let config = state
        .provider_registry
        .resolve_to_llm_config(provider, model)
        .await
        .ok_or((
            StatusCode::UNPROCESSABLE_ENTITY,
            "provider_configuration_unavailable",
        ))?;
    let principal = user
        .map(uar::security::claims::CredentialPrincipal::from_verified_context)
        .transpose()
        .map_err(|_| (StatusCode::FORBIDDEN, "credential_identity_required"))?;
    let decision = state
        .credential_policy
        .resolve_source(
            state.provider_service.as_deref(),
            principal.as_ref(),
            provider,
            config.base_url.as_deref().unwrap_or("configured-provider"),
            session_id,
            None,
            config.api_key.as_deref(),
        )
        .await
        .map_err(|error| {
            use uar::security::credentials::CredentialPolicyError;
            match error.downcast_ref::<CredentialPolicyError>() {
                Some(CredentialPolicyError::IdentityRequired) => {
                    (StatusCode::FORBIDDEN, "credential_identity_required")
                }
                Some(CredentialPolicyError::InstallationIdRequired) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "credential_installation_id_required",
                ),
                Some(CredentialPolicyError::MigrationRequired) => {
                    (StatusCode::CONFLICT, "credential_migration_required")
                }
                Some(CredentialPolicyError::SourceDenied) => {
                    (StatusCode::FORBIDDEN, "credential_source_denied")
                }
                None => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "credential_source_unavailable",
                ),
            }
        })?;
    uar::runtime::turn::bindings::apply_credential_decision(config, &decision)
        .map_err(|_| (StatusCode::FORBIDDEN, "credential_source_denied"))
}

enum BoundAnthropicProjection {
    Wire(&'static str, Value),
    Complete(Value),
}

fn refusal_kind(reason: PublicReadRefusal) -> &'static str {
    match reason {
        PublicReadRefusal::KnowledgeBlocked => "permission_error",
        PublicReadRefusal::ToolOutcomeUnknown => "api_error",
    }
}

fn anthropic_refusal(reason: PublicReadRefusal) -> Value {
    json!({"type":"error","error":{
        "type":refusal_kind(reason), "code":reason.code(), "message":reason.message()
    }})
}

fn refusal_response(reason: PublicReadRefusal, format: fn(PublicReadRefusal) -> Value) -> Response {
    let status = match reason {
        PublicReadRefusal::KnowledgeBlocked => StatusCode::FORBIDDEN,
        PublicReadRefusal::ToolOutcomeUnknown => StatusCode::CONFLICT,
    };
    (status, Json(format(reason))).into_response()
}

fn chat_read_failure(error: PublicRunReadError, format: fn(PublicReadRefusal) -> Value) -> Response {
    match error.refusal() {
        Some(reason) => refusal_response(reason, format),
        None => error.into_response(),
    }
}

fn guard_chat_json(
    response: Response,
    manager: Arc<RunManager>,
    user: UserContext,
    source: uar::domain::runs::Run,
    lease: Option<KnowledgeLease>,
    fallback: Option<(crate::session::Session, String)>,
    format: fn(PublicReadRefusal) -> Value,
) -> Response {
    guard_finite_json(response, lease, async move {
        let mut fresh = match checked_public_run(&manager, &user, &source.run_id).await {
            Ok((_, fresh)) => fresh,
            Err(error) => return Err(error.refusal().unwrap_or(PublicReadRefusal::KnowledgeBlocked)),
        };
        // The staged bytes depend on the original producer even if its retained
        // representation has moved on since the handler serialized the reply.
        if manager.authorize_knowledge_batch_item(&user, &source, false, &mut fresh).await.is_err() {
            return Err(PublicReadRefusal::for_run(&manager, &user, &source.run_id).await);
        }
        if let Some((session, message_id)) = fallback {
            let blocked = manager.blocked_session_knowledge_under_lease(&user, &session, &mut fresh).await;
            if blocked.contains(&message_id) {
                return Err(PublicReadRefusal::for_run(&manager, &user, &source.run_id).await);
            }
        }
        Ok(fresh)
    }, format)
}

async fn api_bound_anthropic_messages(
    state: AppState,
    user: Option<UserContext>,
    req: AnthropicMessagesRequest,
    artifact: crate::uar::domain::artifact::AgentArtifact,
    model: ResolvedModel,
    history: Vec<Value>,
    tool_choice: Option<crate::llm::ToolChoice>,
    parallel_tool_calls: Option<bool>,
    caching_enabled: bool,
) -> Response {
    let Some(user) = user else {
        return anthropic_error_response(
            StatusCode::UNAUTHORIZED,
            "Authenticated owner required for bound-agent Messages",
        );
    };
    let owner = match user.session_owner_key() {
        Ok(owner) => owner,
        Err(_) => {
            return anthropic_error_response(StatusCode::FORBIDDEN, "Invalid Messages principal");
        }
    };
    let Some(store) = state
        .persistence
        .as_ref()
        .cloned()
        .filter(|store| store.supports_durable_client_tools())
    else {
        return anthropic_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Durable caller-tool persistence is unavailable",
        );
    };
    let input = crate::uar::runtime::turn::client_tools::ClientToolInput {
        tools: convert_anthropic_tools_to_openai(&req.tools),
        tool_choice,
        parallel_tool_calls,
        history,
        visible_history: None,
        graph_state: None,
        output_token_cap: req.max_tokens,
        budget_snapshot: None,
        delegation: None,
        protocol: "anthropic".to_owned(),
    };
    if let Err(error) = input.validate() {
        return anthropic_error_response(StatusCode::BAD_REQUEST, &error.to_string());
    }
    if let Some(call_id) = input
        .history
        .last()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        .and_then(|message| message.get("tool_call_id"))
        .and_then(Value::as_str)
    {
        match crate::uar::api::client_tools::load_by_call_id(
            store.as_ref(),
            &owner,
            user.tenant_id.as_ref().map(|tenant| tenant.as_str()),
            &artifact.id,
            call_id,
        )
        .await
        {
            Ok(Some(row))
                if row.protocol == "anthropic"
                    && req
                        .session_id
                        .as_ref()
                        .is_none_or(|session| row.session_id.as_ref() == Some(session)) => {}
            Ok(_) => {
                return anthropic_error_response(
                    StatusCode::CONFLICT,
                    "Caller-tool session binding mismatch",
                );
            }
            Err(error) => {
                return anthropic_error_response(StatusCode::BAD_REQUEST, &error.to_string());
            }
        }
    }
    let (input, claim) = match crate::uar::api::client_tools::prepare(
        state.run_manager.as_ref(),
        store.as_ref(),
        &user,
        &artifact.id,
        &input,
    )
    .await
    {
        Ok(crate::uar::api::client_tools::ClientToolPreparation::Fresh(input)) => (input, None),
        Ok(crate::uar::api::client_tools::ClientToolPreparation::Continue { input, claim }) => {
            (input, Some(claim))
        }
        Ok(crate::uar::api::client_tools::ClientToolPreparation::Replay {
            response, events, knowledge_runs,
        }) => {
            if !req.stream {
                let manager = Arc::clone(&state.run_manager);
                let lease = match checked_retained_knowledge(&manager, &user, &knowledge_runs).await {
                    Ok(lease) => lease,
                    Err(reason) => return refusal_response(reason, anthropic_refusal),
                };
                return guard_finite_json(Json(response).into_response(), lease, async move {
                    checked_retained_knowledge(&manager, &user, &knowledge_runs).await
                }, anthropic_refusal);
            }
            let replay = futures::stream::iter(events.into_iter().map(|event| {
                let name = event.get("event").and_then(Value::as_str).unwrap_or("error");
                let payload = event.get("data").cloned().unwrap_or(Value::Null);
                Ok(anthropic_sse_event(name, payload))
            }));
            let replay = guard_knowledge_frames(
                replay, Arc::clone(&state.run_manager), user, knowledge_runs,
                |reason| vec![anthropic_sse_event("error", anthropic_refusal(reason))],
            );
            return Sse::new(replay).into_response();
        }
        Err(error) if error.is::<KnowledgeBlocked>() => {
            let reason = error.downcast_ref::<PublicReadRefusal>().copied().unwrap_or(PublicReadRefusal::KnowledgeBlocked);
            return refusal_response(reason, anthropic_refusal);
        }
        Err(error) => return anthropic_error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let caller_agent_id = artifact.id.clone();
    let mut request =
        match crate::uar::runtime::turn::RunExecutionRequest::new(artifact, String::new())
            .with_user_context(&user)
        {
            Ok(request) => request,
            Err(error) => {
                return anthropic_error_response(StatusCode::FORBIDDEN, &error.to_string());
            }
        };
    request.session_id = claim
        .as_ref()
        .map_or(req.session_id, |claim| claim.session_id.clone());
    request.client_tools = Some(input);
    request.output_token_cap = req.max_tokens;
    request.host_policy_constraint = Some(crate::uar::domain::policy::RunPolicy {
        model: Some(crate::uar::domain::policy::ModelRoute {
            provider_id: model.provider_id.clone(),
            model_id: model.model_id.clone(),
        }),
        prompt_caching_enabled: Some(caching_enabled),
        ..Default::default()
    });
    let (run_id, startup, mut receiver) =
        match state.run_manager.execute_request_observed(request).await {
            Ok(observed) => observed,
            Err(error) if error.is::<uar::runtime::tool_admission::DispatchOutcomeUnknown>() => {
                return refusal_response(PublicReadRefusal::ToolOutcomeUnknown, anthropic_refusal);
            }
            Err(error) if error.is::<KnowledgeBlocked>() => return refusal_response(PublicReadRefusal::KnowledgeBlocked, anthropic_refusal),
            Err(error) => {
                return anthropic_error_response(StatusCode::BAD_GATEWAY, &error.to_string());
            }
        };
    let response_model = if req.model.is_empty() {
        model.model_id
    } else {
        req.model
    };
    let release_manager = Arc::clone(&state.run_manager);
    let release_user = user.clone();
    let release_run = run_id.clone();
    let projection = async_stream::stream! {
        use crate::uar::domain::events::NormalizedEvent as RunEvent;
        let message_id = format!("msg_{}", Uuid::new_v4().simple());
        let mut recorded = Vec::<Value>::new();
        let start = json!({"type":"message_start","message":{
            "id":message_id,"type":"message","role":"assistant","model":response_model,
            "content":[],"stop_reason":null,"stop_sequence":null,"usage":AnthropicUsage::default(),
            "uar_usage":AnthropicUsage::default().availability()
        }});
        recorded.push(json!({"event":"message_start","data":start}));
        yield Ok::<_, anyhow::Error>(BoundAnthropicProjection::Wire("message_start", start));
        let mut startup = std::collections::VecDeque::from(startup);
        let mut text = String::new();
        let mut text_open = false;
        let mut next_index = 0usize;
        let mut tool_blocks = Vec::<Value>::new();
        let mut staged_tool_wire = Vec::<(&'static str, Value)>::new();
        let mut usage = AnthropicUsage::default();
        let mut failed = None;
        loop {
            let event = if let Some(event) = startup.pop_front() { event } else {
                match receiver.recv().await {
                    Ok(event) => event,
                    Err(error) => { yield Err(anyhow::anyhow!("Messages run observation failed: {error}")); break; }
                }
            };
            let mut wire = Vec::<(&'static str, Value)>::new();
            let mut terminal = false;
            match event.event {
                RunEvent::ChatDelta { text_delta, .. } => {
                    if !text_open {
                        text_open = true;
                        wire.push(("content_block_start", json!({"type":"content_block_start","index":next_index,"content_block":{"type":"text","text":""}})));
                    }
                    text.push_str(&text_delta);
                    wire.push(("content_block_delta", json!({"type":"content_block_delta","index":next_index,"delta":{"type":"text_delta","text":text_delta}})));
                }
                RunEvent::ClientToolsRequested { calls, .. } => {
                    if text_open {
                        staged_tool_wire.push(("content_block_stop", json!({"type":"content_block_stop","index":next_index})));
                        text_open = false;
                        next_index += 1;
                    }
                    for call in calls {
                        let input: Value = match serde_json::from_str(&call.function.arguments) {
                            Ok(input) => input,
                            Err(error) => { failed = Some(format!("Invalid caller-tool arguments: {error}")); break; }
                        };
                        let block = json!({"type":"tool_use","id":call.id,"name":call.function.name,"input":input});
                        staged_tool_wire.push(("content_block_start", json!({"type":"content_block_start","index":next_index,"content_block":{"type":"tool_use","id":call.id,"name":call.function.name,"input":{}}})));
                        staged_tool_wire.push(("content_block_delta", json!({"type":"content_block_delta","index":next_index,"delta":{"type":"input_json_delta","partial_json":input.to_string()}})));
                        staged_tool_wire.push(("content_block_stop", json!({"type":"content_block_stop","index":next_index})));
                        tool_blocks.push(block);
                        next_index += 1;
                    }
                }
                RunEvent::Error { code, .. } if code == KnowledgeBlocked::CODE || code == PublicReadRefusal::ToolOutcomeUnknown.code() => {
                    yield Err(KnowledgeBlocked.into());
                    break;
                }
                RunEvent::Error { code, message, .. } => failed = Some(format!("{code}: {message}")),
                RunEvent::Cancelled { .. } => { failed = Some("Run cancelled".to_owned()); terminal = true; }
                RunEvent::RunDoneWithUsage { input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens, uncached_input_tokens, .. } => {
                    usage = AnthropicUsage::from_reported(input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens, uncached_input_tokens);
                    terminal = true;
                }
                RunEvent::RunDone { .. } => terminal = true,
                _ => {}
            }
            for (name, payload) in wire {
                recorded.push(json!({"event":name,"data":payload}));
                yield Ok(BoundAnthropicProjection::Wire(name, payload));
            }
            if !terminal { continue; }
            match state.run_manager.await_settled_run_status(&run_id).await {
                Ok(crate::uar::domain::runs::RunStatus::Done) => {}
                Ok(status) => {
                    if status == crate::uar::domain::runs::RunStatus::Error
                        && let Some(message) = failed.take()
                    {
                        yield Err(anyhow::anyhow!(message));
                    } else {
                        yield Err(anyhow::anyhow!("Messages run did not settle successfully: {status:?}"));
                    }
                    break;
                }
                Err(error) => { yield Err(error); break; }
            }
            if let Some(message) = failed {
                yield Err(anyhow::anyhow!(message));
                break;
            }
            if !tool_blocks.is_empty() {
                if let Err(error) = crate::uar::api::client_tools::confirm_handoff_for_run(
                    state.run_manager.as_ref(), store.as_ref(), &owner,
                    user.tenant_id.as_ref().map(|tenant| tenant.as_str()), &caller_agent_id, &run_id,
                ).await {
                    yield Err(error);
                    break;
                }
            }
            for (name, payload) in staged_tool_wire {
                recorded.push(json!({"event":name,"data":payload}));
                yield Ok(BoundAnthropicProjection::Wire(name, payload));
            }
            if text_open {
                let payload = json!({"type":"content_block_stop","index":next_index});
                recorded.push(json!({"event":"content_block_stop","data":payload}));
                yield Ok(BoundAnthropicProjection::Wire("content_block_stop", payload));
            }
            let stop = if tool_blocks.is_empty() { "end_turn" } else { "tool_use" };
            let mut content = Vec::<Value>::new();
            if !text.is_empty() { content.push(json!({"type":"text","text":text})); }
            content.extend(tool_blocks);
            let response = json!({"id":message_id,"type":"message","role":"assistant","model":response_model,
                "content":content,"stop_reason":stop,"stop_sequence":null,"usage":usage,"uar_usage":usage.availability()});
            let delta = json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":usage,"uar_usage":usage.availability()});
            let end = json!({"type":"message_stop"});
            recorded.push(json!({"event":"message_delta","data":delta}));
            recorded.push(json!({"event":"message_stop","data":end}));
            if let Some(claim) = &claim {
                let commit = async {
                    let (_run, lease) = checked_public_run(&state.run_manager, &user, &run_id)
                        .await.map_err(|_| KnowledgeBlocked)?;
                    let write = crate::uar::api::client_tools::complete(
                        store.as_ref(), claim, &run_id, response.clone(), recorded,
                    );
                    crate::uar::api::client_tools::bounded_handoff(&state.run_manager, &lease, write).await
                };
                if let Err(error) = commit.await {
                    yield Err(error);
                    break;
                }
            }
            yield Ok(BoundAnthropicProjection::Wire("message_delta", delta));
            yield Ok(BoundAnthropicProjection::Wire("message_stop", end));
            yield Ok(BoundAnthropicProjection::Complete(response));
            break;
        }
    };
    if req.stream {
        let error_manager = Arc::clone(&release_manager);
        let error_user = release_user.clone();
        let error_run = release_run.clone();
        let stream = async_stream::stream! {
            futures::pin_mut!(projection);
            while let Some(item) = projection.next().await {
                match item {
                    Ok(BoundAnthropicProjection::Wire(name, payload)) => yield Ok::<_, std::convert::Infallible>(anthropic_sse_event(name, payload)),
                    Ok(BoundAnthropicProjection::Complete(_)) => {}
                    Err(error) => {
                        let payload = if error.is::<KnowledgeBlocked>() { anthropic_refusal(PublicReadRefusal::for_run(&error_manager, &error_user, &error_run).await) }
                            else { json!({"type":"error","error":{"type":"api_error","message":error.to_string()}}) };
                        yield Ok(anthropic_sse_event("error", payload));
                        break;
                    }
                }
            }
        };
        let stream = guard_public_frames(stream, release_manager, release_user, release_run, |reason| {
            vec![anthropic_sse_event("error", anthropic_refusal(reason))]
        });
        Sse::new(stream).into_response()
    } else {
        futures::pin_mut!(projection);
        while let Some(item) = projection.next().await {
            if matches!(&item, Ok(BoundAnthropicProjection::Wire(..))) {
                continue;
            }
            let (source, lease) = match checked_public_run(&release_manager, &release_user, &release_run).await {
                Ok(allowed) => allowed,
                Err(error) => return chat_read_failure(error, anthropic_refusal),
            };
            match item {
                Ok(BoundAnthropicProjection::Complete(response)) => {
                    return guard_chat_json(Json(response).into_response(), release_manager, release_user, source, lease, None, anthropic_refusal);
                }
                Ok(_) => {}
                Err(error) if error.is::<KnowledgeBlocked>() => {
                    return refusal_response(PublicReadRefusal::for_run(&release_manager, &release_user, &release_run).await, anthropic_refusal);
                }
                Err(error) => {
                    let response = anthropic_error_response(StatusCode::BAD_GATEWAY, &error.to_string());
                    return guard_chat_json(response, release_manager, release_user, source, lease, None, anthropic_refusal);
                }
            }
        }
        anthropic_error_response(
            StatusCode::BAD_GATEWAY,
            "Messages run ended without a response",
        )
    }
}

async fn api_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    user_ctx: Option<axum::Extension<UserContext>>,
    Json(req): Json<AnthropicMessagesRequest>,
) -> Response {
    if req.max_tokens == Some(0) {
        return anthropic_error_response(StatusCode::BAD_REQUEST, "max_tokens must be positive");
    }
    if req.messages.is_empty() {
        return anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "messages must contain at least one message",
        );
    }
    if let Err(response) = validate_anthropic_content(&req).await {
        return response;
    }

    // Input guardrails: screen the last user message for injection/PII before
    // the LLM call. Same config and logic as api_chat_completion (#328).
    if let Some(last_user_text) = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(extract_anthropic_user_text)
    {
        if let Some(finding) =
            uar::guardrails::screen_input(&last_user_text, &state.config.guardrails)
        {
            uar::telemetry::metrics::record_guardrail_flagged(finding.category.as_str());
            tracing::warn!(
                category = %finding.category.as_str(),
                reason = %finding.reason,
                "Anthropic Messages input flagged by guardrail"
            );
            let g = &state.config.guardrails;
            let should_block = match finding.category {
                uar::guardrails::GuardrailCategory::Injection => g.block_on_injection,
                uar::guardrails::GuardrailCategory::Pii => g.block_on_pii,
            };
            if should_block {
                let code = match finding.category {
                    uar::guardrails::GuardrailCategory::Injection => "guardrail_injection_blocked",
                    uar::guardrails::GuardrailCategory::Pii => "guardrail_pii_blocked",
                };
                return anthropic_error_response(StatusCode::BAD_REQUEST, code);
            }
        }
    }

    let resolved_model = match resolve_anthropic_model(&state, &req.model).await {
        Ok(value) => value,
        Err(resp) => return resp,
    };

    let resolved_llm_config = match authorized_http_model(
        &state,
        user_ctx.as_ref().map(|user| &user.0),
        &resolved_model.provider_id,
        &resolved_model.model_id,
        req.session_id.as_deref(),
    )
    .await
    {
        Ok(config) => config,
        Err((status, code)) => return anthropic_error_response(status, code),
    };

    let global_prompt_caching = match &state.settings_manager {
        Some(manager) => manager
            .get_typed::<bool>("prompt_caching.enabled")
            .await
            .ok()
            .flatten()
            .unwrap_or(false),
        None => false,
    };
    let conversation_policy = match (&req.session_id, user_ctx.as_ref()) {
        (Some(session_id), Some(user)) => {
            uar::api::discovery::load_conversation_policy(&state, user, session_id).await
        }
        _ => None,
    };
    let session_override = conversation_policy
        .as_ref()
        .and_then(|policy| policy.prompt_caching_enabled);
    let jwt_principal = user_ctx
        .as_ref()
        .filter(|_| {
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("Bearer "))
                && !headers.contains_key("x-api-key")
        })
        .and_then(|user| uar::api::user_settings::principal_storage_key(user));
    let user_override = if let Some(principal_id) = jwt_principal {
        match state
            .user_settings_store
            .caching_enabled_for(&principal_id)
            .await
        {
            Ok(value) => value,
            Err(error) => {
                tracing::error!(%error, "failed to resolve user prompt-caching preference");
                return anthropic_error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "User settings persistence unavailable",
                );
            }
        }
    } else {
        None
    };
    let effective_caching = crate::uar::domain::prompt_caching::resolve_effective_caching(
        req.prompt_caching_enabled,
        session_override,
        user_override,
        global_prompt_caching,
    );
    tracing::debug!(
        prompt_caching_enabled = effective_caching.enabled,
        source = ?effective_caching.source,
        "Resolved Anthropic-compatible prompt-caching setting"
    );

    // Registered-agent binding: the explicit request `agent_id` wins; else the
    // persisted conversation policy's `agent_id`; else the default agent.
    let agent_selector = req
        .agent_id
        .as_deref()
        .or_else(|| {
            conversation_policy
                .as_ref()
                .and_then(|policy| policy.agent_id.as_deref())
        })
        .or(Some("default-agent"));
    let bound_agent = match agent_selector {
        // Bound targets need the full resolve_bound/admit_bound path with the
        // workspace header (see the chat-completions glue); reject instead of
        // silently widening this route's authority.
        Some(agent_id) if agent_id.starts_with("uar:agent:") => {
            return anthropic_error_response(
                StatusCode::BAD_REQUEST,
                "Bound agent targets (uar:agent:*) are not supported on this route",
            );
        }
        Some(agent_id) => {
            match uar::api::discovery::resolve_agent_for_run(&state, agent_id).await {
                Ok(agent) => Some(agent),
                Err((status, message)) => return anthropic_error_response(status, &message),
            }
        }
        None => None,
    };

    let controls = req
        .tool_choice
        .as_ref()
        .map(AnthropicToolChoiceInput::normalize);
    let parallel = controls.as_ref().and_then(|(_, parallel)| *parallel);
    if parallel.is_some()
        && req.parallel_tool_calls.is_some()
        && parallel != req.parallel_tool_calls
    {
        return anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "Conflicting parallel tool controls",
        );
    }
    if req.tools.iter().any(|tool| !tool._extra.is_empty()) {
        return anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "Unsupported Anthropic tool definition fields",
        );
    }
    let tool_choice = controls.map(|(choice, _)| choice);
    let parallel_tool_calls = parallel.or(req.parallel_tool_calls);
    let openai_messages = convert_anthropic_messages_to_openai(&req);
    if let Some(agent) = bound_agent.clone() {
        if !req._extra.is_empty() {
            return anthropic_error_response(
                StatusCode::BAD_REQUEST,
                "Unsupported request fields for bound-agent Messages execution",
            );
        }
        return api_bound_anthropic_messages(
            state,
            user_ctx.map(|user| user.0),
            req,
            agent,
            resolved_model,
            openai_messages,
            tool_choice,
            parallel_tool_calls,
            effective_caching.enabled,
        )
        .await;
    }
    let mut llm_request = crate::llm::LlmRequest {
        messages: openai_messages,
        tools: convert_anthropic_tools_to_openai(&req.tools),
        tool_choice,
        parallel_tool_calls,
        output_token_cap: req.max_tokens,
        cache_strategy: effective_caching
            .enabled
            .then(crate::llm::anthropic_cache::CacheStrategy::default),
        thinking_config: None,
        anthropic_system: None,
        extra_params: None,
        budget_contract: None,
    };
    if let Err(err) = crate::uar::runtime::context::normalize::normalize_provider_messages(
        &mut llm_request.messages,
    ) {
        tracing::warn!(error = %err, "Anthropic adapter received invalid conversation history");
        return anthropic_error_response(
            StatusCode::BAD_REQUEST,
            "Conversation history violates the provider message contract",
        );
    }

    let driver = match crate::llm::orchestrator::build_driver(&resolved_llm_config) {
        Ok(driver) => driver,
        Err(_) => {
            tracing::error!("Failed to create authorized LLM driver");
            return anthropic_error_response(
                StatusCode::BAD_GATEWAY,
                "Failed to initialize upstream model client",
            );
        }
    };
    if let Err(error) = llm_request.validate_tool_controls() {
        return anthropic_error_response(StatusCode::BAD_REQUEST, &error.to_string());
    }
    let driver_stream = match driver.stream(llm_request).await {
        Ok(stream) => stream,
        Err(error) => {
            if error
                .downcast_ref::<crate::llm::ProviderError>()
                .is_some_and(|error| error.kind == crate::llm::ProviderErrorKind::InvalidRequest)
            {
                return anthropic_error_response(StatusCode::BAD_REQUEST, &error.to_string());
            }
            tracing::error!("Anthropic adapter failed to start authorized stream");
            return anthropic_error_response(
                StatusCode::BAD_GATEWAY,
                "Upstream model request failed",
            );
        }
    };

    let response_model = if req.model.trim().is_empty() {
        resolved_model.model_id
    } else {
        req.model.clone()
    };
    if !req.stream {
        let mut final_text = String::new();
        let mut tool_blocks: Vec<Value> = Vec::new();
        let mut provider_usage: Option<AnthropicUsage> = None;
        let mut estimated_output_tokens: u32 = 0;

        futures::pin_mut!(driver_stream);
        while let Some(next) = driver_stream.next().await {
            match next {
                Ok(DriverEvent::MessageDelta { text }) => {
                    estimated_output_tokens =
                        estimated_output_tokens.saturating_add(estimate_tokens(&text));
                    final_text.push_str(&text);
                }
                Ok(DriverEvent::ToolCallComplete {
                    id,
                    name,
                    arguments_json,
                    ..
                }) => {
                    estimated_output_tokens =
                        estimated_output_tokens.saturating_add(estimate_tokens(&arguments_json));
                    let parsed_input = serde_json::from_str::<Value>(&arguments_json)
                        .unwrap_or_else(|_| json!({ "raw": arguments_json }));
                    tool_blocks.push(json!({
                        "type": "tool_use",
                        "id": ensure_toolu_id(&id),
                        "name": name,
                        "input": parsed_input
                    }));
                }
                Ok(DriverEvent::Usage {
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                    cache_creation_tokens,
                    uncached_input_tokens,
                    ..
                }) => {
                    provider_usage = Some(provider_anthropic_usage(
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                        cache_creation_tokens,
                        uncached_input_tokens,
                    ));
                }
                Ok(DriverEvent::Done) => break,
                Ok(DriverEvent::Error { message, .. }) => {
                    return anthropic_error_response(StatusCode::BAD_GATEWAY, &message);
                }
                Err(err) => {
                    tracing::error!(error = %err, "Anthropic adapter stream error");
                    return anthropic_error_response(
                        StatusCode::BAD_GATEWAY,
                        "Upstream model stream failed",
                    );
                }
                _ => {}
            }
        }

        let usage = finalized_anthropic_usage(provider_usage, estimated_output_tokens);

        let mut content = Vec::<Value>::new();
        if !final_text.is_empty() {
            content.push(json!({
                "type": "text",
                "text": final_text
            }));
        }
        content.extend(tool_blocks);

        return Json(json!({
            "id": format!("msg_{}", Uuid::new_v4().simple()),
            "type": "message",
            "role": "assistant",
            "model": response_model,
            "content": content,
            "stop_reason": if content.iter().any(|b| b.get("type").and_then(Value::as_str).is_some_and(|t| t == "tool_use")) {
                "tool_use"
            } else {
                "end_turn"
            },
            "stop_sequence": Value::Null,
            "usage": usage,
            "uar_usage": usage.availability()
        }))
        .into_response();
    }

    let stream = async_stream::stream! {
        let message_id = format!("msg_{}", Uuid::new_v4().simple());
        let mut active_block: Option<ActiveAnthropicBlock> = None;
        let mut tool_tracks: HashMap<usize, ToolTrack> = HashMap::new();
        let mut next_block_index: usize = 0;
        let mut saw_tool_use = false;
        let mut estimated_output_tokens: u32 = 0;
        let mut provider_usage: Option<AnthropicUsage> = None;
        let mut finalized = false;

        yield Ok::<Event, std::convert::Infallible>(anthropic_sse_event("message_start", json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "model": response_model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": AnthropicUsage::default(),
                "uar_usage": AnthropicUsage::default().availability()
            }
        })));

        futures::pin_mut!(driver_stream);
        while let Some(next) = driver_stream.next().await {
            match next {
                Ok(DriverEvent::MessageDelta { text }) => {
                    if text.is_empty() {
                        continue;
                    }

                    if let Some(ActiveAnthropicBlock::Tool { index, .. }) = active_block.take() {
                        yield Ok(anthropic_sse_event("content_block_stop", json!({
                            "type": "content_block_stop",
                            "index": index
                        })));
                    }

                    let text_index = match active_block {
                        Some(ActiveAnthropicBlock::Text { index }) => index,
                        _ => {
                            let index = next_block_index;
                            next_block_index = next_block_index.saturating_add(1);
                            active_block = Some(ActiveAnthropicBlock::Text { index });
                            yield Ok(anthropic_sse_event("content_block_start", json!({
                                "type": "content_block_start",
                                "index": index,
                                "content_block": {
                                    "type": "text",
                                    "text": ""
                                }
                            })));
                            index
                        }
                    };

                    estimated_output_tokens = estimated_output_tokens.saturating_add(estimate_tokens(&text));
                    yield Ok(anthropic_sse_event("content_block_delta", json!({
                        "type": "content_block_delta",
                        "index": text_index,
                        "delta": {
                            "type": "text_delta",
                            "text": text
                        }
                    })));
                }
                Ok(DriverEvent::ToolCallDelta {
                    call_index,
                    id,
                    name,
                    arguments_delta,
                }) => {
                    if let Some(ActiveAnthropicBlock::Text { index }) = active_block.take() {
                        yield Ok(anthropic_sse_event("content_block_stop", json!({
                            "type": "content_block_stop",
                            "index": index
                        })));
                    }

                    let track = tool_tracks.entry(call_index).or_insert_with(|| ToolTrack {
                        index: {
                            let index = next_block_index;
                            next_block_index = next_block_index.saturating_add(1);
                            index
                        },
                        id: ensure_toolu_id(
                            id.as_deref()
                                .unwrap_or(format!("toolu_{}", Uuid::new_v4().simple()).as_str()),
                        ),
                        name: name.clone().unwrap_or_else(|| "tool".to_string()),
                        input_json: String::new(),
                        sent_json: String::new(),
                        started: false,
                    });

                    if let Some(tool_id) = id {
                        track.id = ensure_toolu_id(&tool_id);
                    }
                    if let Some(tool_name) = name {
                        track.name = tool_name;
                    }

                    if !track.started {
                        track.started = true;
                        yield Ok(anthropic_sse_event("content_block_start", json!({
                            "type": "content_block_start",
                            "index": track.index,
                            "content_block": {
                                "type": "tool_use",
                                "id": track.id,
                                "name": track.name,
                                "input": {}
                            }
                        })));
                    }
                    active_block = Some(ActiveAnthropicBlock::Tool {
                        index: track.index,
                        call_index,
                    });

                    if let Some(delta) = arguments_delta
                        && !delta.is_empty()
                    {
                        estimated_output_tokens =
                            estimated_output_tokens.saturating_add(estimate_tokens(&delta));
                        track.sent_json.push_str(&delta);
                        track.input_json.push_str(&delta);
                        yield Ok(anthropic_sse_event("content_block_delta", json!({
                            "type": "content_block_delta",
                            "index": track.index,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": delta
                            }
                        })));
                    }
                }
                Ok(DriverEvent::ToolCallComplete {
                    call_index,
                    id,
                    name,
                    arguments_json,
                }) => {
                    if let Some(ActiveAnthropicBlock::Text { index }) = active_block.take() {
                        yield Ok(anthropic_sse_event("content_block_stop", json!({
                            "type": "content_block_stop",
                            "index": index
                        })));
                    }

                    let track = tool_tracks.entry(call_index).or_insert_with(|| ToolTrack {
                        index: {
                            let index = next_block_index;
                            next_block_index = next_block_index.saturating_add(1);
                            index
                        },
                        id: ensure_toolu_id(&id),
                        name: name.clone(),
                        input_json: String::new(),
                        sent_json: String::new(),
                        started: false,
                    });

                    track.id = ensure_toolu_id(&id);
                    track.name = name.clone();

                    if !track.started {
                        track.started = true;
                        yield Ok(anthropic_sse_event("content_block_start", json!({
                            "type": "content_block_start",
                            "index": track.index,
                            "content_block": {
                                "type": "tool_use",
                                "id": track.id,
                                "name": track.name,
                                "input": {}
                            }
                        })));
                    }

                    let remaining_json = if track.sent_json.is_empty() {
                        arguments_json.clone()
                    } else if arguments_json.starts_with(&track.sent_json) {
                        arguments_json[track.sent_json.len()..].to_string()
                    } else {
                        String::new()
                    };

                    if !remaining_json.is_empty() {
                        estimated_output_tokens = estimated_output_tokens
                            .saturating_add(estimate_tokens(&remaining_json));
                        track.sent_json.push_str(&remaining_json);
                        yield Ok(anthropic_sse_event("content_block_delta", json!({
                            "type": "content_block_delta",
                            "index": track.index,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": remaining_json
                            }
                        })));
                    }

                    track.input_json = arguments_json;

                    if let Some(ActiveAnthropicBlock::Tool { index, call_index: active_call }) = active_block {
                        if active_call == call_index {
                            yield Ok(anthropic_sse_event("content_block_stop", json!({
                                "type": "content_block_stop",
                                "index": index
                            })));
                            active_block = None;
                        }
                    }
                    saw_tool_use = true;
                }
                Ok(DriverEvent::Usage {
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                    cache_creation_tokens,
                    uncached_input_tokens,
                    ..
                }) => {
                    provider_usage = Some(provider_anthropic_usage(
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                        cache_creation_tokens,
                        uncached_input_tokens,
                    ));
                }
                Ok(DriverEvent::Done) => {
                    if let Some(block) = active_block.take() {
                        let index = match block {
                            ActiveAnthropicBlock::Text { index } => index,
                            ActiveAnthropicBlock::Tool { index, .. } => index,
                        };
                        yield Ok(anthropic_sse_event("content_block_stop", json!({
                            "type": "content_block_stop",
                            "index": index
                        })));
                    }

                    let usage = finalized_anthropic_usage(
                        provider_usage.clone(),
                        estimated_output_tokens,
                    );
                    yield Ok(anthropic_sse_event("message_delta", json!({
                        "type": "message_delta",
                        "delta": {
                            "stop_reason": if saw_tool_use { "tool_use" } else { "end_turn" },
                            "stop_sequence": Value::Null
                        },
                        "usage": usage,
                        "uar_usage": usage.availability()
                    })));
                    yield Ok(anthropic_sse_event("message_stop", json!({
                        "type": "message_stop"
                    })));
                    finalized = true;
                    break;
                }
                Ok(DriverEvent::Error { message, .. }) => {
                    tracing::error!("Anthropic adapter upstream error: {}", message);
                    if let Some(block) = active_block.take() {
                        let index = match block {
                            ActiveAnthropicBlock::Text { index } => index,
                            ActiveAnthropicBlock::Tool { index, .. } => index,
                        };
                        yield Ok(anthropic_sse_event("content_block_stop", json!({
                            "type": "content_block_stop",
                            "index": index
                        })));
                    }
                    let usage = finalized_anthropic_usage(
                        provider_usage.clone(),
                        estimated_output_tokens,
                    );
                    yield Ok(anthropic_sse_event("message_delta", json!({
                        "type": "message_delta",
                        "delta": {
                            "stop_reason": "error",
                            "stop_sequence": Value::Null
                        },
                        "usage": usage,
                        "uar_usage": usage.availability()
                    })));
                    yield Ok(anthropic_sse_event("message_stop", json!({
                        "type": "message_stop"
                    })));
                    finalized = true;
                    break;
                }
                Err(err) => {
                    tracing::error!(error = %err, "Anthropic adapter upstream stream error");
                    if let Some(block) = active_block.take() {
                        let index = match block {
                            ActiveAnthropicBlock::Text { index } => index,
                            ActiveAnthropicBlock::Tool { index, .. } => index,
                        };
                        yield Ok(anthropic_sse_event("content_block_stop", json!({
                            "type": "content_block_stop",
                            "index": index
                        })));
                    }
                    let usage = finalized_anthropic_usage(
                        provider_usage.clone(),
                        estimated_output_tokens,
                    );
                    yield Ok(anthropic_sse_event("message_delta", json!({
                        "type": "message_delta",
                        "delta": {
                            "stop_reason": "error",
                            "stop_sequence": Value::Null
                        },
                        "usage": usage,
                        "uar_usage": usage.availability()
                    })));
                    yield Ok(anthropic_sse_event("message_stop", json!({
                        "type": "message_stop"
                    })));
                    finalized = true;
                    break;
                }
                _ => {}
            }
        }

        if !finalized {
            if let Some(block) = active_block.take() {
                let index = match block {
                    ActiveAnthropicBlock::Text { index } => index,
                    ActiveAnthropicBlock::Tool { index, .. } => index,
                };
                yield Ok(anthropic_sse_event("content_block_stop", json!({
                    "type": "content_block_stop",
                    "index": index
                })));
            }
            let usage = finalized_anthropic_usage(
                provider_usage,
                estimated_output_tokens,
            );
            yield Ok(anthropic_sse_event("message_delta", json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": if saw_tool_use { "tool_use" } else { "end_turn" },
                    "stop_sequence": Value::Null
                },
                "usage": usage,
                "uar_usage": usage.availability()
            })));
            yield Ok(anthropic_sse_event("message_stop", json!({
                "type": "message_stop"
            })));
        }
    };

    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// OpenAI-style message payload. Raw content deliberately has no Debug projection.
#[derive(Deserialize)]
struct OpenAiMessageInput {
    role: String,
    #[serde(default)]
    content: serde_json::Value,
    #[serde(default)]
    tool_calls: Vec<uar::api::openai::types::OpenAIToolCall>,
    #[serde(default)]
    tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StreamMode {
    #[default]
    Openai,
    Agui,
    Dual,
    /// Official AG-UI protocol event vocabulary (`RUN_STARTED`,
    /// `TEXT_MESSAGE_CONTENT`, `TOOL_CALL_*`, `STATE_DELTA`, `RUN_FINISHED`,
    /// `RUN_ERROR`) instead of UAR's legacy `agui.*` names — CH-21/CH-18.
    /// What CopilotKit / Microsoft Agent Framework / Oracle A2UI clients
    /// (e.g. LibreFang) expect on the wire.
    #[serde(rename = "agui_spec")]
    AguiSpec,
}

impl StreamMode {
    fn cursor_format(&self) -> u8 {
        match self {
            Self::Openai => 0,
            Self::Agui => 1,
            Self::Dual => 2,
            Self::AguiSpec => 3,
        }
    }

    fn emits_openai_chunks(&self) -> bool {
        matches!(self, Self::Openai | Self::Dual)
    }

    /// Legacy `agui.*`-named events (`Agui`/`Dual` only — unchanged
    /// behavior; `AguiSpec` uses [`Self::emits_agui_spec_chunks`] instead so
    /// existing consumers of the legacy names are unaffected).
    fn emits_agui_chunks(&self) -> bool {
        matches!(self, Self::Agui | Self::Dual)
    }

    /// Official AG-UI spec-vocabulary events (`AguiSpec` only).
    fn emits_agui_spec_chunks(&self) -> bool {
        matches!(self, Self::AguiSpec)
    }
}

/// OpenAI-compatible completion request with UAR extensions.
/// Raw caller content deliberately has no Debug projection.
#[derive(Deserialize)]
pub(crate) struct ChatCompletionRequest {
    /// Native-chat logical identity, durably retained by the client before POST.
    #[serde(default)]
    client_turn_id: Option<String>,
    #[serde(default)]
    user_message_id: Option<String>,
    #[serde(default)]
    response_format: Option<crate::llm::response_format::ResponseFormat>,
    /// Model name (`gpt-5.2`) or provider-scoped (`openai/gpt-5.2`).
    #[serde(default)]
    model: Option<String>,
    /// OpenAI standard messages array.
    #[serde(default)]
    messages: Vec<OpenAiMessageInput>,
    /// Convenience single-message field.
    #[serde(default)]
    message: Option<String>,
    /// Optional temperature (accepted for compatibility).
    #[serde(default)]
    temperature: Option<f32>,
    /// Caller-owned function declarations; these never grant host execution.
    #[serde(default)]
    tools: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    tool_choice: Option<serde_json::Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    max_completion_tokens: Option<u32>,
    /// Stream response chunks if true.
    #[serde(default)]
    stream: bool,
    /// Streaming payload mode: `openai` (default), `agui`, `dual`, or
    /// `agui_spec` (official AG-UI event vocabulary — CH-21/CH-18).
    #[serde(default, alias = "stream_format")]
    stream_mode: StreamMode,
    /// Optional UAR extension; header is preferred.
    #[serde(default)]
    session_id: Option<String>,
    /// Files attached to this message (uploaded via POST /api/upload).
    #[serde(default)]
    attachments: Vec<crate::uar::api::upload::AttachmentInput>,
    /// Set to false to disable memory injection and auto-capture for this turn.
    /// Defaults to true (respects global/agent memory config).
    #[serde(default = "default_true")]
    memory_enabled: bool,
    /// Per-request prompt-caching override.
    ///
    /// `true` — enable caching for this turn (highest priority).
    /// `false` — disable caching for this turn.
    /// `null` / absent — inherit from user → agent → global settings.
    #[serde(default)]
    prompt_caching_enabled: Option<bool>,
    /// Agent id to use for this run.
    ///
    /// When present, overrides the session agent-config side-channel so the
    /// selected agent is authoritative on the request body (not a prior POST).
    /// Falls through to session → default-agent in the absence of this field.
    #[serde(default)]
    agent_id: Option<String>,
    /// Typed per-turn UAR policy override.
    #[serde(default)]
    run_policy: Option<uar::domain::policy::RunPolicy>,
    /// Optional UAR client rendering support and requested Presentation mode.
    #[serde(flatten)]
    presentation_negotiation: uar::a2ui::presentation_selection::PresentationNegotiation,
}

#[inline]
fn default_true() -> bool {
    true
}

/// Original caller intent only. The durable reservation stores its digest,
/// never this rich content or an authentication credential. Resolved mutable
/// catalog/settings state cannot turn a retry into a second logical turn.
fn native_chat_semantic_payload(req: &ChatCompletionRequest, headers: &HeaderMap) -> Value {
    json!({
        "model": req.model, "agent_id": req.agent_id,
        "message": req.message,
        "messages": req.messages.iter().map(|message| json!({
            "role":message.role,"content":message.content,
            "tool_calls":message.tool_calls,"tool_call_id":message.tool_call_id,
        })).collect::<Vec<_>>(),
        "attachments": req.attachments.iter().map(|attachment| json!({
            "id":attachment.id,"filename":attachment.filename,"content_type":attachment.content_type,
            "url":attachment.url,"text_content":attachment.text_content,
        })).collect::<Vec<_>>(),
        "temperature":req.temperature,"tools":req.tools,"tool_choice":req.tool_choice,
        "parallel_tool_calls":req.parallel_tool_calls,"max_tokens":req.max_tokens,
        "max_completion_tokens":req.max_completion_tokens,"response_format":req.response_format,
        "memory_enabled":req.memory_enabled,"prompt_caching_enabled":req.prompt_caching_enabled,
        "run_policy":req.run_policy,"presentation":req.presentation_negotiation,
        "stream":req.stream,"stream_mode":req.stream_mode.cursor_format(),
        "workspace_id":uar::api::targets::workspace(headers),
    })
}

fn native_chat_admission_error(error: &anyhow::Error) -> Response {
    let (status, code) = match error.to_string().as_str() {
        "native_chat_turn_conflict" => (StatusCode::CONFLICT, "native_chat_turn_conflict"),
        "invalid_native_chat_identity" => (StatusCode::BAD_REQUEST, "invalid_native_chat_identity"),
        "native_chat_recovery_unavailable" => (
            StatusCode::SERVICE_UNAVAILABLE,
            "native_chat_recovery_unavailable",
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "native_chat_admission_unconfirmed",
        ),
    };
    openai_error_response(
        status,
        "Native chat admission was not confirmed; reconcile the original turn before any new submission",
        Some(code),
    )
}

#[derive(Debug, Serialize)]
struct OpenAiErrorBody {
    error: OpenAiErrorPayload,
}

#[derive(Debug, Serialize)]
struct OpenAiErrorPayload {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: Option<String>,
}

#[derive(Debug, Serialize)]
struct OpenAiChatCompletionResponse {
    id: String,
    object: &'static str,
    created: i64,
    model: String,
    choices: Vec<OpenAiChatChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<serde_json::Value>,
    session_id: String,
}

#[derive(Debug, Serialize)]
struct OpenAiChatChoice {
    index: usize,
    message: OpenAiAssistantMessage,
    finish_reason: String,
}

#[derive(Debug, Serialize)]
struct OpenAiAssistantMessage {
    role: &'static str,
    content: String,
}

#[derive(Debug, Serialize)]
struct OpenAiChunk {
    id: String,
    object: &'static str,
    created: i64,
    model: String,
    choices: Vec<OpenAiChunkChoice>,
}

#[derive(Debug, Serialize)]
struct OpenAiTerminalChunk {
    #[serde(flatten)]
    chunk: OpenAiChunk,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct OpenAiChunkChoice {
    index: usize,
    delta: OpenAiDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    finish_reason: Option<&'static str>,
}

#[derive(Debug, Serialize, Default)]
struct OpenAiDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAiDeltaToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_results: Option<Vec<OpenAiDeltaToolResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skills: Option<Vec<OpenAiDeltaSkill>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_updates: Option<Vec<OpenAiDeltaContextUpdate>>,
}

#[derive(Debug, Serialize)]
struct OpenAiDeltaToolCall {
    index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    call_type: Option<&'static str>,
    function: OpenAiDeltaToolCallFunction,
}

#[derive(Debug, Serialize)]
struct OpenAiDeltaToolCallFunction {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<String>,
}

#[derive(Debug, Serialize)]
struct OpenAiDeltaToolResult {
    index: usize,
    id: String,
    name: String,
    content: String,
    success: bool,
}

#[derive(Debug, Serialize)]
struct OpenAiDeltaSkill {
    id: String,
    title: String,
    selection_method: String,
}

#[derive(Debug, Serialize)]
struct OpenAiDeltaContextUpdate {
    strategy: crate::uar::domain::context::ContextStrategy,
    messages_removed: usize,
    tokens_saved: usize,
    was_applied: bool,
    summary_generated: bool,
}

#[derive(Debug)]
struct ResolvedModel {
    provider_id: String,
    model_id: String,
}

fn openai_error_response(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    (
        status,
        Json(OpenAiErrorBody {
            error: OpenAiErrorPayload {
                message: message.to_string(),
                error_type: "invalid_request_error".to_string(),
                param: Some("model".to_string()),
                code: code.map(ToString::to_string),
            },
        }),
    )
        .into_response()
}

fn openai_refusal(reason: PublicReadRefusal) -> Value {
    json!({"error":{"message":reason.message(), "type":refusal_kind(reason), "code":reason.code()}})
}

fn chat_refusal_frames(run_id: &str, mode: &StreamMode, reason: PublicReadRefusal) -> Vec<Event> {
    let error = uar::domain::events::NormalizedEvent::Error {
        run_id: run_id.to_owned(),
        code: reason.code().to_owned(),
        message: reason.message().to_owned(),
    };
    chat_error_frames(mode, &error, openai_refusal(reason))
}

fn chat_error_frames(mode: &StreamMode, error: &uar::domain::events::NormalizedEvent, openai: Value) -> Vec<Event> {
    let mut frames = Vec::new();
    for (name, payload) in [
        mode.emits_agui_chunks().then(|| to_agui_event(error)).flatten(),
        mode.emits_agui_spec_chunks().then(|| to_agui_spec_event(error)).flatten(),
        to_runtime_entity_event(error),
    ].into_iter().flatten() {
        frames.push(Event::default().event(name).data(payload.to_string()));
    }
    if mode.emits_openai_chunks() {
        frames.push(Event::default().data(openai.to_string()));
        frames.push(Event::default().data("[DONE]"));
    }
    frames
}

/// Resume the exact native sequence after subscriber lag. A synthetic terminal
/// carries no resumable cursor when the missing interval cannot be reconstructed.
fn live_chat_events(
    mut rx: tokio::sync::broadcast::Receiver<StreamEvent>,
    manager: Arc<RunManager>,
    user: UserContext,
    run_id: String,
    mut last_id: u64,
) -> impl futures::Stream<Item = StreamEvent> {
    use tokio::sync::broadcast::error::RecvError;
    async_stream::stream! {
        let mut recovered = Vec::new().into_iter();
        loop {
            let event = if let Some(event) = recovered.next() {
                event
            } else {
                match rx.recv().await {
                    Ok(event) => event,
                    Err(RecvError::Closed) => break,
                    Err(RecvError::Lagged(_)) => {
                        match observer_history(&manager, &user, &run_id).await {
                            Ok((events, _, true)) => {
                                recovered = events.into_iter();
                                continue;
                            }
                            Err(error) => {
                                if let Some(reason) = error.refusal() {
                                    yield StreamEvent { id: last_id, event: uar::domain::events::NormalizedEvent::Error {
                                        run_id: run_id.clone(), code: reason.code().into(), message: reason.message().into(),
                                    }};
                                } else {
                                    yield uar::api::routes::unrecoverable_stream_gap(&run_id, last_id);
                                }
                            }
                            Ok(_) => yield uar::api::routes::unrecoverable_stream_gap(&run_id, last_id),
                        }
                        break;
                    }
                }
            };
            if event.id <= last_id { continue; }
            if last_id.checked_add(1) != Some(event.id) {
                yield uar::api::routes::unrecoverable_stream_gap(&run_id, last_id);
                break;
            }
            last_id = event.id;
            yield event;
        }
    }
}

/// Parse only typed current-turn parts. Strings, including JSON-looking strings,
/// remain text; unknown keys/forms are not silently erased by deserialization.
fn parse_current_chat_content(value: &Value) -> Result<crate::llm::MessageContent, Response> {
    use crate::llm::{ContentPart, ImageUrl, MessageContent};

    let invalid = || {
        openai_error_response(
            StatusCode::BAD_REQUEST,
            "Content must be text or ordered text/image_url parts with supported fields",
            Some("invalid_content_part"),
        )
    };
    match value {
        Value::String(text) => Ok(MessageContent::text(text.clone())),
        Value::Array(parts) => {
            let mut content = Vec::with_capacity(parts.len());
            for part in parts {
                let object = part.as_object().ok_or_else(&invalid)?;
                match object.get("type").and_then(Value::as_str) {
                    Some("text") if object.len() == 2 => {
                        let text = object
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(&invalid)?;
                        content.push(ContentPart::text(text));
                    }
                    Some("image_url") if object.len() == 2 => {
                        let image = object
                            .get("image_url")
                            .and_then(Value::as_object)
                            .ok_or_else(&invalid)?;
                        if image.keys().any(|key| key != "url" && key != "detail") {
                            return Err(invalid());
                        }
                        let url = image
                            .get("url")
                            .and_then(Value::as_str)
                            .ok_or_else(&invalid)?;
                        let detail = match image.get("detail") {
                            None => None,
                            Some(Value::String(detail)) => Some(detail.clone()),
                            Some(_) => return Err(invalid()),
                        };
                        content.push(ContentPart::ImageUrl {
                            image_url: ImageUrl {
                                url: url.to_owned(),
                                detail,
                            },
                        });
                    }
                    _ => return Err(invalid()),
                }
            }
            Ok(MessageContent::parts(content))
        }
        _ => Err(invalid()),
    }
}

/// Admit one current user turn; earlier caller history is not a multimodal replay
/// API. Never discard an image while accepting the remaining text as success.
async fn admit_current_chat_content(
    req: &ChatCompletionRequest,
) -> Result<(crate::llm::MessageContent, String), Response> {
    use crate::llm::inline_image::{
        MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES, validate_inline_image,
    };
    use crate::llm::{ContentPart, MessageContent};

    // Preserve legacy text precedence: a nonblank convenience message wins;
    // a blank one falls through to the last user message. Ignored multimodal
    // input still refuses below rather than being silently discarded.
    let convenience_message = req
        .message
        .as_ref()
        .filter(|message| !message.trim().is_empty());
    if req.attachments.iter().any(|attachment| {
        attachment
            .content_type
            .to_ascii_lowercase()
            .starts_with("image/")
    }) {
        return Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "Image attachments are unsupported; use inline current-user image_url parts",
            Some("unsupported_image_attachment"),
        ));
    }
    let current_index = if convenience_message.is_some() {
        None
    } else {
        req.messages
            .iter()
            .rposition(|message| message.role.eq_ignore_ascii_case("user"))
    };
    for (index, message) in req.messages.iter().enumerate() {
        if Some(index) == current_index {
            continue;
        }
        let text_only = match &message.content {
            Value::Null | Value::String(_) => true,
            Value::Array(parts) => parts.iter().all(|part| {
                part.as_object().is_some_and(|object| {
                    object.len() == 2
                        && object.get("type").and_then(Value::as_str) == Some("text")
                        && object.get("text").is_some_and(Value::is_string)
                })
            }),
            _ => false,
        };
        if !text_only {
            if convenience_message.is_some() {
                return Err(openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "Convenience message would discard supplied image or unsupported content",
                    Some("ambiguous_message_input"),
                ));
            }
            return Err(openai_error_response(
                StatusCode::BAD_REQUEST,
                "Only the current user message may contain images; caller multimodal history replay is unsupported",
                Some("unsupported_multimodal_history"),
            ));
        }
    }
    let mut content = if let Some(message) = convenience_message {
        MessageContent::text(message.clone())
    } else if let Some(index) = current_index {
        parse_current_chat_content(&req.messages[index].content)?
    } else {
        return Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "Request must include message or a current user message in messages",
            Some("invalid_request"),
        ));
    };

    // Document text remains context before the user's original ordered parts.
    let mut attachments: Vec<ContentPart> = req
        .attachments
        .iter()
        .filter_map(|attachment| {
            attachment
                .text_content
                .as_ref()
                .map(|text| ContentPart::text(format!("[{}]\n{}", attachment.filename, text)))
        })
        .collect();
    if !attachments.is_empty() {
        match content {
            MessageContent::Text { content } => attachments.push(ContentPart::text(content)),
            MessageContent::Parts { content } => attachments.extend(content),
        }
        content = MessageContent::parts(attachments);
    }
    let text = match &content {
        MessageContent::Text { content } => content.clone(),
        MessageContent::Parts { content } => content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::ImageUrl { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    if text.trim().is_empty() && !content.has_images() {
        return Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "Current user content must contain text or an inline image",
            Some("invalid_request"),
        ));
    }
    if let MessageContent::Parts { content: parts } = &content {
        let images: Vec<_> = parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::ImageUrl { image_url } => Some(image_url),
                ContentPart::Text { .. } => None,
            })
            .collect();
        if images.len() > MAX_INLINE_IMAGES {
            return Err(openai_error_response(
                StatusCode::BAD_REQUEST,
                "Current user content permits at most 8 images",
                Some("too_many_images"),
            ));
        }
        // Bound the combined encoded input before any decoding, including for
        // internal callers that do not pass through the HTTP body limit.
        let encoded_bytes = images
            .iter()
            .try_fold(0usize, |sum, image| sum.checked_add(image.url.len()));
        if encoded_bytes.is_none_or(|bytes| bytes > MAX_INLINE_IMAGE_BYTES) {
            return Err(openai_error_response(
                StatusCode::BAD_REQUEST,
                "Inline images exceed the 10 MiB encoded limit",
                Some("image_too_large"),
            ));
        }
        for image in images {
            let metadata = validate_inline_image(image).await.map_err(|error| {
                let status = if matches!(
                    error.code,
                    "image_decoder_busy" | "image_decoder_unavailable"
                ) {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::BAD_REQUEST
                };
                openai_error_response(status, error.message, Some(error.code))
            })?;
            tracing::debug!(
                mime_type = metadata.mime_type,
                encoded_bytes = metadata.encoded_bytes,
                decoded_bytes = metadata.decoded_bytes,
                "Admitted inline image"
            );
        }
    }
    Ok((content, text))
}

fn extract_cookie_session_id(headers: &HeaderMap) -> Option<String> {
    let cookie_header = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie_header.split(';').map(str::trim).find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if name == "uar_session_id" {
            Some(value.to_string())
        } else {
            None
        }
    })
}

fn invalid_session_id_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "message": "session_id must be a valid UUID",
                "type": "invalid_request_error",
                "param": "session_id",
                "code": "invalid_session_id"
            }
        })),
    )
        .into_response()
}

fn validate_uuid_session_id(value: &str) -> Result<String, Response> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    Uuid::parse_str(trimmed)
        .map(|id| id.to_string())
        .map_err(|_| invalid_session_id_response())
}

fn resolve_session_id(
    req: &ChatCompletionRequest,
    headers: &HeaderMap,
) -> Result<Option<String>, Response> {
    if let Some(value) = headers
        .get("x-uar-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.trim().is_empty())
    {
        return validate_uuid_session_id(value).map(Some);
    }

    if let Some(value) = &req.session_id
        && !value.trim().is_empty()
    {
        return validate_uuid_session_id(value).map(Some);
    }

    if let Some(value) = extract_cookie_session_id(headers)
        && !value.trim().is_empty()
    {
        return validate_uuid_session_id(&value).map(Some);
    }

    Ok(None)
}

async fn resolve_requested_model(
    state: &AppState,
    requested_model: Option<&str>,
) -> Result<ResolvedModel, Response> {
    let requested = requested_model.unwrap_or("").trim();
    let selector = if requested.contains('/') {
        requested.to_owned()
    } else {
        let id = state.provider_registry.default_id().await.ok_or_else(|| {
            openai_error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Select and verify a default provider/model in settings",
                Some("model_not_configured"),
            )
        })?;
        let provider = state.provider_registry.get(&id).await.ok_or_else(|| {
            openai_error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Default provider is unavailable",
                Some("model_not_configured"),
            )
        })?;
        let model = if requested.is_empty() {
            provider.default_model.as_deref().unwrap_or("")
        } else {
            requested
        };
        format!("{id}/{model}")
    };
    let (route, _) = state
        .run_manager
        .target_sources()
        .verified_model(&selector)
        .await
        .map_err(|message| {
            openai_error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                &message,
                Some("model_not_verified"),
            )
        })?;
    Ok(ResolvedModel {
        provider_id: route.provider_id,
        model_id: route.model_id,
    })
}

/// Resolve the route for a turn that no policy scope named a model for. The
/// registry's system default serves it. Only when that default cannot be
/// verified (no default, disabled provider, unverified model) does the
/// configured `llm_config.model` serve it, and only when that model verifies
/// itself; the flag is true in that case. If the fallback is unusable too, the
/// original refusal stands. A route a scope named never comes through here, so
/// a failing scoped model is never replaced.
async fn resolve_unscoped_model(state: &AppState) -> Result<(ResolvedModel, bool), Response> {
    let refusal = match resolve_requested_model(state, None).await {
        Ok(model) => return Ok((model, false)),
        Err(refusal) => refusal,
    };
    let Some((provider_id, model_id)) = state.run_manager.configured_fallback_model() else {
        return Err(refusal);
    };
    match state
        .run_manager
        .target_sources()
        .verified_model(&format!("{provider_id}/{model_id}"))
        .await
    {
        Ok((route, _)) => Ok((
            ResolvedModel {
                provider_id: route.provider_id,
                model_id: route.model_id,
            },
            true,
        )),
        Err(_) => Err(refusal),
    }
}

/// Cursor for one runtime event and, optionally, one projected SSE frame.
#[derive(Clone, Copy)]
struct ChatStreamCursor {
    event_id: u64,
    frame: Option<usize>,
    format: Option<u8>,
}

impl ChatStreamCursor {
    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split(':');
        let event_id = parts.next()?.parse().ok()?;
        let (frame, format) = match (parts.next(), parts.next()) {
            (None, None) => (None, None),
            (Some(frame), Some(format)) => (Some(frame.parse().ok()?), Some(format.parse().ok()?)),
            _ => return None,
        };
        if parts.next().is_some() || format.is_some_and(|format| format > 3) {
            return None;
        }
        Some(Self {
            event_id,
            frame,
            format,
        })
    }

    fn precedes(self, event_id: u64, frame: usize) -> bool {
        event_id > self.event_id
            || (event_id == self.event_id && self.frame.is_some_and(|last| frame > last))
    }

    fn includes_source(self, event_id: u64) -> bool {
        event_id > self.event_id || (event_id == self.event_id && self.frame.is_some())
    }
}

fn caller_openai_request(
    req: &ChatCompletionRequest,
) -> Result<Option<uar::api::openai::types::ChatCompletionRequest>, Response> {
    let caller = req.tools.is_some()
        || req.tool_choice.is_some()
        || req.parallel_tool_calls.is_some()
        || req.messages.iter().any(|message| {
            !message.tool_calls.is_empty()
                || message.tool_call_id.is_some()
                || message.role == "tool"
        });
    if !caller {
        return Ok(None);
    }
    if req.message.is_some() {
        return Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "Caller tools require messages without the legacy message alias",
            Some("ambiguous_client_tool_history"),
        ));
    }
    if !matches!(req.stream_mode, StreamMode::Openai) || !req.attachments.is_empty() {
        return Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "Caller tools require the OpenAI stream format and message-contained text history",
            Some("unsupported_client_tool_payload"),
        ));
    }
    if req.messages.is_empty() {
        return Err(openai_error_response(
            StatusCode::BAD_REQUEST,
            "Caller tools require a complete messages history",
            Some("invalid_messages"),
        ));
    }
    let mut messages = Vec::with_capacity(req.messages.len());
    for message in &req.messages {
        let content = match &message.content {
            Value::String(text) => Some(text.clone()),
            Value::Null => None,
            _ => {
                return Err(openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "Caller-tool message content must be text or assistant null content with calls",
                    Some("unsupported_client_tool_content"),
                ));
            }
        };
        messages.push(uar::api::openai::types::OpenAIMessage {
            role: message.role.clone(),
            content,
            tool_calls: message.tool_calls.clone(),
            tool_call_id: message.tool_call_id.clone(),
        });
    }
    let tools = serde_json::from_value(Value::Array(req.tools.clone().unwrap_or_default()))
        .map_err(|error| {
            openai_error_response(
                StatusCode::BAD_REQUEST,
                &error.to_string(),
                Some("invalid_client_tools"),
            )
        })?;
    let caller = uar::api::openai::types::ChatCompletionRequest {
        model: req.model.clone().unwrap_or_default(),
        messages,
        tools,
        stream: req.stream,
        tool_choice: req.tool_choice.clone(),
        parallel_tool_calls: req.parallel_tool_calls,
        presentation_negotiation: req.presentation_negotiation.clone(),
    };
    caller.client_tool_input().map_err(|error| {
        openai_error_response(
            StatusCode::BAD_REQUEST,
            &error,
            Some("invalid_client_tools"),
        )
    })?;
    Ok(Some(caller))
}

/// OpenAI-compatible completion endpoint with explicit, owner-bound SSE replay.
pub(crate) async fn api_chat_completion(
    State(state): State<AppState>,
    axum::Extension(user_ctx): axum::Extension<UserContext>,
    credential_capture: Option<axum::Extension<AuthenticatedCredentialCapture>>,
    headers: HeaderMap,
    Json(req): Json<ChatCompletionRequest>,
) -> Response {
    let resume = match (headers.get("x-uar-run-id"), headers.get("last-event-id")) {
        (None, None) => None,
        (Some(run), Some(cursor)) if req.stream => {
            match (
                run.to_str().ok(),
                cursor.to_str().ok().and_then(ChatStreamCursor::parse),
            ) {
                (Some(run), Some(cursor)) if !run.trim().is_empty() => {
                    Some((run.to_owned(), cursor))
                }
                _ => {
                    return openai_error_response(
                        StatusCode::BAD_REQUEST,
                        "Invalid chat replay identity or cursor",
                        Some("invalid_replay_cursor"),
                    );
                }
            }
        }
        _ => {
            return openai_error_response(
                StatusCode::BAD_REQUEST,
                "Chat replay requires stream=true, x-uar-run-id and Last-Event-ID together",
                Some("invalid_replay_request"),
            );
        }
    };
    let mut caller_request = match caller_openai_request(&req) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if let Some(format) = &req.response_format {
        if let Err(error) = format.validate() {
            return openai_error_response(
                StatusCode::BAD_REQUEST,
                &error.to_string(),
                Some("invalid_response_format"),
            );
        }
    }
    if caller_request.is_some() && resume.is_some() {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "Caller-tool retries use the exact messages/result batch",
            Some("unsupported_client_tool_cursor"),
        );
    }
    if req.max_tokens == Some(0)
        || req.max_completion_tokens == Some(0)
        || matches!((req.max_tokens, req.max_completion_tokens), (Some(first), Some(second)) if first != second)
    {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "Output token caps must be positive and consistent",
            Some("invalid_output_token_cap"),
        );
    }
    let resuming = resume.is_some();
    if req.client_turn_id.is_some() != req.user_message_id.is_some() {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "Native chat requires both client_turn_id and user_message_id",
            Some("invalid_native_chat_identity"),
        );
    }
    if req.client_turn_id.is_some() && caller_request.is_some() {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "Caller-tool continuations use their existing durable batch identity",
            Some("unsupported_native_chat_identity"),
        );
    }
    if req.client_turn_id.is_some() && !resuming {
        match resolve_session_id(&req, &headers) {
            Ok(Some(session_id)) => {
                if uar::security::claims::CredentialPrincipal::from_verified_context(&user_ctx)
                    .is_err()
                {
                    return openai_error_response(
                        StatusCode::UNAUTHORIZED,
                        "Native chat recovery requires a verified principal",
                        Some("invalid_run_principal"),
                    );
                }
                let Some(db) = state.persistence.as_ref() else {
                    return openai_error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Durable native chat recovery is unavailable",
                        Some("native_chat_recovery_unavailable"),
                    );
                };
                if let (Some(turn), Some(message)) = (&req.client_turn_id, &req.user_message_id) {
                    match uar::api::chat_turns::find_existing_native_chat_turn(
                        db.as_ref(),
                        &user_ctx,
                        &session_id,
                        turn,
                        message,
                        uar::api::targets::workspace(&headers).map(str::to_owned),
                        &native_chat_semantic_payload(&req, &headers),
                    )
                    .await
                    {
                        Ok(Some(binding)) => {
                            return uar::api::chat_turns::native_chat_receipt(
                                &state.run_manager,
                                &user_ctx,
                                &binding,
                            )
                            .await;
                        }
                        Ok(None) => {}
                        Err(error) => return native_chat_admission_error(&error),
                    }
                }
            }
            Ok(None) => {
                return openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "A stable session is required for native chat recovery",
                    Some("invalid_native_chat_identity"),
                );
            }
            Err(response) => return response,
        }
    }
    let cursor = resume.as_ref().map(|(_, cursor)| *cursor);
    let cursor_format = req.stream_mode.cursor_format();
    if cursor.is_some_and(|cursor| cursor.format.is_some_and(|format| format != cursor_format)) {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "Replay stream format differs from the cursor",
            Some("replay_format_mismatch"),
        );
    }
    if let Some(temp) = req.temperature {
        tracing::debug!(temperature = temp, "temperature received");
    }
    if let Some(tools) = &req.tools {
        tracing::debug!(
            tool_count = tools.len(),
            "caller function declarations received"
        );
    }

    let (run_id, session_id, model_name, agent_id_for_policy, effective_input, response_timeout_ms) =
        if let Some((run_id, _)) = &resume {
            let owner =
                match uar::runtime::actor::messages::ActorOwner::from_verified_context(&user_ctx) {
                    Ok(owner) => owner,
                    Err(_) => {
                        return openai_error_response(
                            StatusCode::UNAUTHORIZED,
                            "Chat replay requires authenticated identity",
                            Some("invalid_run_principal"),
                        );
                    }
                };
            let Some(run) = state.run_manager.get_run_for_owner(&owner, run_id).await else {
                return openai_error_response(
                    StatusCode::NOT_FOUND,
                    "Replay run is unavailable",
                    Some("run_not_found"),
                );
            };
            let Some(session_id) = &run.conversation_id else {
                return openai_error_response(
                    StatusCode::CONFLICT,
                    "Run has no chat session",
                    Some("chat_replay_unavailable"),
                );
            };
            let requested_session = match resolve_session_id(&req, &headers) {
                Ok(session) => session,
                Err(response) => return response,
            };
            if requested_session.as_ref().is_some_and(|requested| requested != session_id) {
                return openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "Replay session does not match the original run",
                    Some("replay_session_mismatch"),
                );
            }
            let model = run
                .context
                .get("effective_run_policy")
                .and_then(|policy| policy.get("model"));
            let route = model.and_then(|model| {
                Some((
                    model.get("provider_id")?.as_str()?,
                    model.get("model_id")?.as_str()?,
                ))
            });
            let Some((provider, model)) = route else {
                return openai_error_response(
                    StatusCode::CONFLICT,
                    "Original chat model metadata is unavailable",
                    Some("chat_replay_unavailable"),
                );
            };
            if state.run_manager.authorize_run_knowledge(&user_ctx, &run).await.is_err() {
                return refusal_response(PublicReadRefusal::for_run(&state.run_manager, &user_ctx, &run_id).await, openai_refusal);
            }
            (
                run_id.clone(),
                session_id.clone(),
                format!("{provider}/{model}"),
                run.agent_id,
                String::new(),
                None,
            )
        } else {
            let (current_user_content, input_message) = match admit_current_chat_content(&req).await
            {
                Ok(admitted) => admitted,
                Err(response) => return response,
            };

            // Input guardrails: screen for prompt-injection / PII before the LLM call.
            // Detect-only by default (the finding is emitted on the run stream after it
            // starts); injection is blocked here only when explicitly enabled. The
            // finding carries a category + short reason — never the raw input.
            let input_finding =
                uar::guardrails::screen_input(&input_message, &state.config.guardrails);
            if let Some(ref finding) = input_finding {
                uar::telemetry::metrics::record_guardrail_flagged(finding.category.as_str());
                tracing::warn!(
                    category = %finding.category.as_str(),
                    reason = %finding.reason,
                    "Chat input flagged by guardrail"
                );
                let g = &state.config.guardrails;
                let should_block = match finding.category {
                    uar::guardrails::GuardrailCategory::Injection => g.block_on_injection,
                    uar::guardrails::GuardrailCategory::Pii => g.block_on_pii,
                };
                if should_block {
                    let code = match finding.category {
                        uar::guardrails::GuardrailCategory::Injection => {
                            "guardrail_injection_blocked"
                        }
                        uar::guardrails::GuardrailCategory::Pii => "guardrail_pii_blocked",
                    };
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": {
                                "message": "Input rejected by guardrail policy",
                                "type": "guardrail_blocked",
                                "code": code
                            }
                        })),
                    )
                        .into_response();
                }
            }

            let mut session_id = match resolve_session_id(&req, &headers) {
                Ok(Some(value)) => value,
                Ok(None) => Uuid::new_v4().to_string(),
                Err(resp) => return resp,
            };

            let mut turn_policy = req.run_policy.clone().unwrap_or_default();
            let target_selector = req
                .model
                .as_deref()
                .filter(|model| model.starts_with("uar:agent:"))
                .or_else(|| {
                    req.agent_id
                        .as_deref()
                        .filter(|agent| agent.starts_with("uar:agent:"))
                });
            let mut selected_bound = None;
            let mut target_receipt = None;
            if let Some(selector) = target_selector {
                let binding_id = match uar::api::targets::target_binding_id(selector) {
                    Ok(Some(id)) => id,
                    _ => {
                        return openai_error_response(
                            StatusCode::BAD_REQUEST,
                            "Invalid agent target",
                            Some("target_invalid"),
                        );
                    }
                };
                let Some(workspace) = uar::api::targets::workspace(&headers) else {
                    return openai_error_response(
                        StatusCode::BAD_REQUEST,
                        "Agent target requires x-uar-workspace-id",
                        Some("workspace_required"),
                    );
                };
                let bound = match uar::api::targets::resolve_bound(
                    &state.collaboration_catalog,
                    &user_ctx,
                    workspace,
                    &binding_id,
                )
                .await
                {
                    Ok(bound) => bound,
                    Err(message) => {
                        return openai_error_response(
                            StatusCode::CONFLICT,
                            &message,
                            Some("target_binding_unavailable"),
                        );
                    }
                };
                if req
                    .agent_id
                    .as_deref()
                    .is_some_and(|agent| agent != selector && agent != bound.artifact.id)
                    || turn_policy
                        .agent_id
                        .as_deref()
                        .is_some_and(|agent| agent != bound.artifact.id)
                    || (req
                        .model
                        .as_deref()
                        .is_some_and(|model| model.starts_with("uar:agent:") && model != selector))
                {
                    return openai_error_response(
                        StatusCode::BAD_REQUEST,
                        "Contradictory agent and model selections",
                        Some("target_selection_conflict"),
                    );
                }
                let override_model = req
                    .model
                    .as_deref()
                    .filter(|model| !model.starts_with("uar:agent:"));
                let target = match state
                    .run_manager
                    .target_sources()
                    .admit_bound(&bound, override_model, workspace)
                    .await
                {
                    Ok(target) => target,
                    Err(message) => {
                        return openai_error_response(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            &message,
                            Some("model_not_verified"),
                        );
                    }
                };
                turn_policy.agent_id = Some(bound.artifact.id.clone());
                turn_policy.model = Some(uar::domain::policy::ModelRoute {
                    provider_id: target.provider_id.clone(),
                    model_id: target.model_id.clone(),
                });
                target_receipt = Some(target);
                selected_bound = Some(bound);
            } else {
                if let Some(agent_id) = &req.agent_id {
                    turn_policy.agent_id = Some(agent_id.clone());
                    turn_policy.chat_mode = Some(
                        if matches!(agent_id.as_str(), "default-agent" | "orchestrator-agent") {
                            uar::domain::policy::ChatMode::Uar
                        } else {
                            uar::domain::policy::ChatMode::Agent
                        },
                    );
                } else if req.model.is_some() {
                    turn_policy.agent_id = Some("default-agent".into());
                }
                if let Some(requested_model) = req.model.as_deref() {
                    let resolved =
                        match resolve_requested_model(&state, Some(requested_model)).await {
                            Ok(model) => model,
                            Err(response) => return response,
                        };
                    turn_policy.model = Some(uar::domain::policy::ModelRoute {
                        provider_id: resolved.provider_id,
                        model_id: resolved.model_id,
                    });
                }
            }
            let inherited_chat_model = turn_policy.model.is_none() && caller_request.is_none();
            if !req.memory_enabled {
                turn_policy.memory_enabled = Some(false);
            }
            let initial_agent_id = turn_policy.agent_id.as_deref().unwrap_or("default-agent");
            let mut agent = match &selected_bound {
                Some(bound) => bound.artifact.clone(),
                None => match uar::api::discovery::resolve_agent_for_run(&state, initial_agent_id)
                    .await
                {
                    Ok(agent) => agent,
                    Err(error) => return error.into_response(),
                },
            };
            if let Some(call_id) = caller_request
                .as_ref()
                .and_then(|request| request.messages.last())
                .filter(|message| message.role == "tool")
                .and_then(|message| message.tool_call_id.as_deref())
            {
                let owner = match user_ctx.session_owner_key() {
                    Ok(owner) => owner,
                    Err(_) => {
                        return openai_error_response(
                            StatusCode::UNAUTHORIZED,
                            "Invalid caller-tool principal",
                            Some("invalid_run_principal"),
                        );
                    }
                };
                let Some(store) = state.persistence.as_ref() else {
                    return openai_error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Durable caller-tool persistence is unavailable",
                        Some("durable_client_tools_unsupported"),
                    );
                };
                let row = match uar::api::client_tools::load_by_call_id(
                    store.as_ref(),
                    &owner,
                    user_ctx.tenant_id.as_ref().map(|tenant| tenant.as_str()),
                    &agent.id,
                    call_id,
                )
                .await
                {
                    Ok(Some(row)) => row,
                    Ok(None) => {
                        return openai_error_response(
                            StatusCode::CONFLICT,
                            "Caller-tool continuation is unavailable",
                            Some("client_tool_continuation_rejected"),
                        );
                    }
                    Err(error) => {
                        return openai_error_response(
                            StatusCode::CONFLICT,
                            &error.to_string(),
                            Some("client_tool_continuation_rejected"),
                        );
                    }
                };
                let Some(saved_session) = row.session_id else {
                    return openai_error_response(
                        StatusCode::CONFLICT,
                        "Caller-tool session is unavailable",
                        Some("client_tool_continuation_rejected"),
                    );
                };
                match resolve_session_id(&req, &headers) {
                    Ok(Some(requested)) if requested != saved_session => {
                        return openai_error_response(
                            StatusCode::CONFLICT,
                            "Caller-tool session does not match the pending batch",
                            Some("client_tool_continuation_rejected"),
                        );
                    }
                    Err(response) => return response,
                    _ => session_id = saved_session,
                }
            }
            let mut effective_run_policy = uar::api::discovery::resolve_effective_run_policy(
                &state,
                &user_ctx,
                &session_id,
                &agent,
                Some(turn_policy.clone()),
            )
            .await;
            if let Some(effective_agent_id) = effective_run_policy.agent_id.clone()
                && effective_agent_id != agent.id
            {
                if selected_bound.is_some() {
                    return openai_error_response(
                        StatusCode::CONFLICT,
                        "Policy cannot replace an admitted agent target",
                        Some("target_policy_conflict"),
                    );
                }
                agent =
                    match uar::api::discovery::resolve_agent_for_run(&state, &effective_agent_id)
                        .await
                    {
                        Ok(agent) => agent,
                        Err(error) => return error.into_response(),
                    };
                effective_run_policy = uar::api::discovery::resolve_effective_run_policy(
                    &state,
                    &user_ctx,
                    &session_id,
                    &agent,
                    Some(turn_policy),
                )
                .await;
            }

            let inherited_chat_model = inherited_chat_model
                && effective_run_policy.provenance.get("model")
                    != Some(&uar::domain::policy::PolicyScope::Conversation);
            let effective_model_name = effective_run_policy
                .model
                .as_ref()
                .map(|model| format!("{}/{}", model.provider_id, model.model_id));
            // No scope named a route: the registry's system default serves this
            // turn. The model is resolved here, once, at admission, and bound into
            // the policy below; a later default change cannot reach this turn.
            let route_from_system_default = effective_model_name.is_none();
            let (resolved_model, served_by_configured_fallback) = if route_from_system_default {
                match resolve_unscoped_model(&state).await {
                    Ok(resolved) => resolved,
                    Err(response) => return response,
                }
            } else {
                match resolve_requested_model(&state, effective_model_name.as_deref()).await {
                    Ok(model) => (model, false),
                    Err(response) => return response,
                }
            };
            if selected_bound.is_none() {
                agent.policy.provider.default.provider = resolved_model.provider_id.clone();
                agent.policy.provider.default.model = resolved_model.model_id.clone();
            }
            effective_run_policy.model = Some(uar::domain::policy::ModelRoute {
                provider_id: resolved_model.provider_id.clone(),
                model_id: resolved_model.model_id.clone(),
            });
            if served_by_configured_fallback {
                effective_run_policy.model_origin =
                    Some(uar::domain::policy::ModelOrigin::ConfiguredFallback);
                effective_run_policy.model_origin_since = None;
            } else if route_from_system_default {
                effective_run_policy.model_origin =
                    Some(uar::domain::policy::ModelOrigin::SystemDefault);
                effective_run_policy.model_origin_since =
                    uar::domain::policy::system_default_activation_time(
                        state.settings_manager.as_deref(),
                        Some(resolved_model.provider_id.as_str()),
                    )
                    .await;
            }
            if target_receipt.is_none() {
                let selector =
                    format!("{}/{}", resolved_model.provider_id, resolved_model.model_id);
                let (_, proof) = match state
                    .run_manager
                    .target_sources()
                    .verified_model(&selector)
                    .await
                {
                    Ok(value) => value,
                    Err(message) => {
                        return openai_error_response(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            &message,
                            Some("model_not_verified"),
                        );
                    }
                };
                target_receipt = Some(uar::api::targets::TargetReceipt {
                    version: 1,
                    id: selector,
                    kind: "model".into(),
                    agent_id: agent.id.clone(),
                    provider_id: resolved_model.provider_id.clone(),
                    model_id: resolved_model.model_id.clone(),
                    verified_at: proof.verified_at,
                    configuration_digest: proof.configuration_digest,
                    definition: None,
                    binding: None,
                    workspace_id: uar::api::targets::workspace(&headers).map(str::to_owned),
                    instance_id: None,
                });
            }

            let agent_id_for_policy = agent.id.clone();
            let (effective_resilience_policy, policy_source) =
                resolve_effective_resilience_policy(&state, &agent_id_for_policy).await;

            tracing::info!(
                name: "resilience.policy.effective",
                agent_id = %agent_id_for_policy,
                source = ?policy_source,
                request_timeout_ms = effective_resilience_policy.request_timeout_ms,
                retries_enabled = effective_resilience_policy.retries_enabled,
                retry_max_attempts = effective_resilience_policy.retry_max_attempts,
                retry_base_delay_ms = effective_resilience_policy.retry_base_delay_ms,
                retry_max_delay_ms = effective_resilience_policy.retry_max_delay_ms,
                "Resolved effective resilience policy"
            );

            // Text-only projection feeds memory/run context. The independently admitted
            // typed content is attached to the host request below without serialization.
            let effective_input = input_message;

            // --- Prompt caching: resolve effective setting for this request ---
            let global_prompt_caching = match &state.settings_manager {
                Some(manager) => manager
                    .get_typed::<bool>("prompt_caching.enabled")
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(false),
                None => false,
            };
            let request_override = req.prompt_caching_enabled.or_else(|| {
                (effective_run_policy
                    .provenance
                    .get("prompt_caching_enabled")
                    == Some(&uar::domain::policy::PolicyScope::Turn))
                .then_some(effective_run_policy.prompt_caching_enabled)
            });
            let session_override = (effective_run_policy
                .provenance
                .get("prompt_caching_enabled")
                == Some(&uar::domain::policy::PolicyScope::Conversation))
            .then_some(effective_run_policy.prompt_caching_enabled);
            let jwt_principal = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .filter(|value| value.starts_with("Bearer "))
                .filter(|_| !headers.contains_key("x-api-key"))
                .and_then(|_| uar::api::user_settings::principal_storage_key(&user_ctx));
            let user_override = if let Some(principal_id) = jwt_principal {
                match state
                    .user_settings_store
                    .caching_enabled_for(&principal_id)
                    .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::error!(%error, "failed to resolve user prompt-caching preference");
                        return openai_error_response(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "User settings persistence unavailable",
                            Some("user_settings_unavailable"),
                        );
                    }
                }
            } else {
                None
            };
            let effective_prompt_caching =
                crate::uar::domain::prompt_caching::resolve_effective_caching(
                    request_override,
                    session_override,
                    user_override,
                    global_prompt_caching,
                );
            effective_run_policy.prompt_caching_enabled = effective_prompt_caching.enabled;
            tracing::debug!(
                prompt_caching_enabled = effective_prompt_caching.enabled,
                source = ?effective_prompt_caching.source,
                user_id = %user_ctx.user_id,
                "Resolved effective prompt-caching setting"
            );

            // --- Memory: context injection (pre-LLM-call) ---
            // Build context block and collect the raw hits so we can stream them to the client.
            let (memory_recall_items, memory_context_provenance) =
                if effective_run_policy.memory_enabled {
                    if let Some(svc) = &state.memory_service {
                        let result = context_builder::build_context_with_hits(
                            svc,
                            &effective_input,
                            &user_ctx,
                            Some(&agent.id),
                            Some(&session_id),
                            &resolved_model.model_id,
                        )
                        .await;
                        if !result.block.is_empty() {
                            tracing::debug!(
                                chars = result.block.len(),
                                hits = result.hits.len(),
                                "Memory context block assembled"
                            );
                        }
                        // Convert surreal_memory::Memory → MemoryItem for the stream event.
                        let items: Vec<MemoryItem> = result
                            .hits
                            .iter()
                            .map(|mem| {
                                let scope_label = format!("{:?}", mem.scope).to_lowercase();
                                let type_label = format!("{:?}", mem.memory_type).to_lowercase();
                                MemoryItem {
                                    key: mem
                                        .id
                                        .as_ref()
                                        .and_then(|r| {
                                            serde_json::to_value(r)
                                                .ok()
                                                .and_then(|v| v.as_str().map(str::to_string))
                                        })
                                        .unwrap_or_else(|| format!("{scope_label}/{type_label}")),
                                    value: mem.content.clone(),
                                    source: "memory_context".to_string(),
                                    scope: Some(scope_label),
                                    memory_type: Some(type_label),
                                    importance: Some(mem.importance),
                                }
                            })
                            .collect();
                        (items, result.provenance)
                    } else {
                        (
                            vec![],
                            context_builder::MemoryContextProvenance::excluded(
                                context_builder::MemoryContextStatus::Unavailable,
                                "memory_service_unavailable",
                            ),
                        )
                    }
                } else {
                    (
                        vec![],
                        context_builder::MemoryContextProvenance::excluded(
                            if req.memory_enabled {
                                context_builder::MemoryContextStatus::Disabled
                            } else {
                                context_builder::MemoryContextStatus::OptOut
                            },
                            if req.memory_enabled {
                                "memory_injection_disabled"
                            } else {
                                "memory_turn_opt_out"
                            },
                        ),
                    )
                };

            let bound_execution = selected_bound.is_some();
            let candidate = match selected_bound {
                Some(bound) => uar::runtime::turn::RunExecutionRequest::from_bound_agent(
                    bound,
                    effective_input.clone(),
                    uar::api::user_settings::principal_storage_key(&user_ctx).unwrap_or_default(),
                    uar::api::targets::workspace(&headers)
                        .unwrap_or_default()
                        .to_owned(),
                    Arc::clone(&state.collaboration_catalog),
                ),
                None => {
                    uar::runtime::turn::RunExecutionRequest::new(agent, effective_input.clone())
                }
            };
            let candidate = candidate.with_admitted_current_user_content(current_user_content);
            let mut run_request = match candidate.with_user_context(&user_ctx) {
                Ok(request) => request,
                Err(_) => {
                    return openai_error_response(
                        StatusCode::UNAUTHORIZED,
                        "Invalid run principal",
                        Some("invalid_run_principal"),
                    );
                }
            };
            run_request.target_selection = target_receipt.map(|receipt| json!(receipt));
            run_request.inherited_chat_model = inherited_chat_model;
            run_request = run_request.with_credential_capture(
                credential_capture.map(|axum::Extension(capture)| capture),
            );
            run_request.session_id = Some(session_id.clone());
            run_request.memory_hits = memory_recall_items;
            run_request.memory_context_provenance = Some(memory_context_provenance);
            run_request.client_turn_id = req.client_turn_id.clone();
            run_request.user_message_id = req.user_message_id.clone();
            run_request.resolved_policy = Some(effective_run_policy);
            run_request.presentation_negotiation = req.presentation_negotiation.clone();
            run_request.output_token_cap = req.max_completion_tokens.or(req.max_tokens);
            run_request.response_format = req.response_format.clone();
            if let Some(mut caller) = caller_request.take() {
                caller.model =
                    format!("{}/{}", resolved_model.provider_id, resolved_model.model_id);
                return uar::api::openai::routes::execute_prepared_chat_completion(
                    state,
                    user_ctx,
                    caller,
                    run_request,
                    input_finding,
                    Some(effective_resilience_policy.request_timeout_ms),
                )
                .await;
            }
            let reserved_run_id =
                if let (Some(turn), Some(message)) = (&req.client_turn_id, &req.user_message_id) {
                    let Some(db) = state.persistence.as_ref() else {
                        return openai_error_response(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Durable native chat recovery is unavailable",
                            Some("native_chat_recovery_unavailable"),
                        );
                    };
                    match uar::api::chat_turns::reserve_native_chat_turn(
                        db.as_ref(),
                        &user_ctx,
                        &session_id,
                        turn,
                        message,
                        uar::api::targets::workspace(&headers).map(str::to_owned),
                        &native_chat_semantic_payload(&req, &headers),
                    )
                    .await
                    {
                        Ok(uar::api::chat_turns::NativeChatReservation::New(binding)) => {
                            Some(binding.native_run_id)
                        }
                        Ok(uar::api::chat_turns::NativeChatReservation::Existing(binding)) => {
                            return uar::api::chat_turns::native_chat_receipt(
                                &state.run_manager,
                                &user_ctx,
                                &binding,
                            )
                            .await;
                        }
                        Err(error) => return native_chat_admission_error(&error),
                    }
                } else {
                    None
                };
            let run_id = if let Some(run_id) = reserved_run_id {
                if bound_execution {
                    match state
                        .run_manager
                        .execute_bound_request_with_run_id(run_request, run_id)
                        .await
                    {
                        Ok(id) => id,
                        Err(_) => {
                            return openai_error_response(
                                StatusCode::CONFLICT,
                                "Target binding changed after turn reservation; reconcile the original turn",
                                Some("target_binding_changed"),
                            );
                        }
                    }
                } else {
                    state
                        .run_manager
                        .execute_request_with_run_id(run_request, run_id)
                        .await
                }
            } else if bound_execution {
                match state.run_manager.execute_bound_request(run_request).await {
                    Ok(id) => id,
                    Err(error) => {
                        return openai_error_response(
                            StatusCode::CONFLICT,
                            &error.to_string(),
                            Some("target_binding_changed"),
                        );
                    }
                }
            } else {
                state.run_manager.execute_request(run_request).await
            };

            // Surface a non-blocking input-guardrail finding on the run's event stream
            // (recorded in history before the client subscribes, so it replays).
            if let Some(finding) = input_finding {
                state
                    .run_manager
                    .emit_to_run(
                        &run_id,
                        uar::domain::events::NormalizedEvent::GuardrailFlagged {
                            run_id: Some(run_id.clone()),
                            category: finding.category.as_str().to_string(),
                            reason: finding.reason,
                        },
                    )
                    .await;
            }

            (
                run_id,
                session_id,
                format!("{}/{}", resolved_model.provider_id, resolved_model.model_id),
                agent_id_for_policy,
                effective_input,
                Some(effective_resilience_policy.request_timeout_ms),
            )
        };

    let Some(rx) = state.run_manager.subscribe(&run_id).await else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": {
                    "message": "Failed to subscribe to run stream",
                    "type": "server_error"
                }
            })),
        )
            .into_response();
    };

    let completion_id = format!("chatcmpl-{run_id}");
    let created = Utc::now().timestamp();

    // Capture per-request values needed inside the stream closure.
    // The manager may narrow memory policy for a representation or team run.
    // A client's opt-in alone cannot authorize the post-stream memory write.
    let req_memory_enabled = req.memory_enabled
        && !resuming
        && state
            .run_manager
            .get_run_for_context(&user_ctx, &run_id)
            .await
            .and_then(|run| {
                run.context
                    .get("effective_run_policy")
                    .and_then(|policy| policy.get("memory_enabled"))
                    .and_then(Value::as_bool)
            })
            == Some(true);
    let stream_user_ctx = user_ctx.clone();
    let history = match observer_history(&state.run_manager, &user_ctx, &run_id).await {
        Ok((events, _, true)) => events,
        Ok((_, _, false)) => return openai_error_response(
            StatusCode::CONFLICT, "Chat run history is incomplete", Some("STREAM_GAP"),
        ),
        Err(error) => return chat_read_failure(error, openai_refusal),
    };
    let replay_max_id = history.last().map_or(0, |event| event.id);
    let live = live_chat_events(
        rx, Arc::clone(&state.run_manager), user_ctx.clone(), run_id.clone(), replay_max_id,
    );

    if req.stream {
        let emit_openai_chunks = req.stream_mode.emits_openai_chunks();
        let emit_agui_chunks = req.stream_mode.emits_agui_chunks();
        let emit_agui_spec_chunks = req.stream_mode.emits_agui_spec_chunks();
        let stream_session_id = session_id.clone();
        // Keep an extra copy for the response headers (stream_session_id is moved into the closure).
        let response_session_id = session_id.clone();
        // Expose the server-assigned run_id so clients can target the cancel
        // endpoint (POST /api/uar/runs/{run_id}/cancel) and resume the stream.
        let response_run_id = run_id.clone();
        let stream_model_name = model_name.clone();
        let stream_completion_id = completion_id.clone();
        if let Some(cursor) = cursor {
            let (_run, _lease) = match checked_public_run(&state.run_manager, &user_ctx, &run_id).await {
                Ok(admission) => admission,
                Err(error) => return chat_read_failure(error, openai_refusal),
            };
            // Frame ordinals depend on prior text/reasoning/tool lifecycle
            // state. A retained cursor alone is insufficient after prefix
            // eviction; do not reconstruct a different projection silently.
            if history.first().is_some_and(|event| event.id > 1) {
                return openai_error_response(
                    StatusCode::GONE,
                    "Chat replay projection history has expired",
                    Some("replay_history_expired"),
                );
            }
            let required = cursor
                .event_id
                .saturating_add(u64::from(cursor.frame.is_none()));
            if history.first().is_some_and(|event| event.id > required) {
                return openai_error_response(
                    StatusCode::GONE,
                    "Chat replay cursor is outside retained history",
                    Some("replay_history_expired"),
                );
            }
            if cursor.event_id > replay_max_id {
                return openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "Chat replay cursor is ahead of the run",
                    Some("invalid_replay_cursor"),
                );
            }
        }
        let (prior, replay): (Vec<_>, Vec<_>) = history
            .into_iter()
            .partition(|event| cursor.is_some_and(|cursor| !cursor.includes_source(event.id)));

        // Clone into stream-owned variables.
        let stream_memory_service = state.memory_service.clone();
        let stream_agent_id = agent_id_for_policy.clone();
        // Last-subscriber-drop guard: owned by the stream generator so a client
        // disconnect (generator dropped) cancels the run iff no subscriber
        // remains after a short grace period.
        let disconnect_guard = uar::runtime::manager::RunDisconnectGuard::new(
            Arc::clone(&state.run_manager),
            run_id.clone(),
        );
        let release_manager = Arc::clone(&state.run_manager);
        let release_user = user_ctx.clone();
        let release_mode = req.stream_mode.clone();

        let stream = async_stream::stream! {
            let _disconnect_guard = disconnect_guard;
            // Selection/submission provenance comes from persisted host events.
            // Nonempty retrieval hits are not evidence of provider submission.

            if emit_openai_chunks && !resuming {
                let first = OpenAiChunk {
                    id: stream_completion_id.clone(),
                    object: "chat.completion.chunk",
                    created,
                    model: stream_model_name.clone(),
                    choices: vec![OpenAiChunkChoice {
                        index: 0,
                        delta: OpenAiDelta {
                            role: Some("assistant"),
                            content: None,
                            tool_calls: None,
                            tool_results: None,
                            skills: None,
                            context_updates: None,
                        },
                        finish_reason: None,
                    }],
                };
                let first_json = serde_json::to_string(&first).unwrap_or_else(|_| "{}".to_string());
                yield Ok::<Event, std::convert::Infallible>(Event::default().data(first_json));
            }

            let mut tool_name_by_id: HashMap<String, String> = HashMap::new();
            let mut seen_agui_spec_tool_call_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut agui_spec_text_started = false;
            let mut agui_spec_reasoning_started = false;
            let mut assistant_text_for_capture = String::new();
            let user_text_for_capture = effective_input.clone();
            let mut terminal_already_seen = false;
            for event in prior {
                match event.event {
                    uar::domain::events::NormalizedEvent::ChatDelta { .. } => agui_spec_text_started = true,
                    uar::domain::events::NormalizedEvent::ThinkingDelta { .. }
                    | uar::domain::events::NormalizedEvent::ReasoningDelta { .. } => agui_spec_reasoning_started = true,
                    uar::domain::events::NormalizedEvent::ToolDelta { tool_call_id, .. } => {
                        seen_agui_spec_tool_call_ids.insert(tool_call_id);
                    }
                    uar::domain::events::NormalizedEvent::ToolStart { tool_call_id, tool, .. } => {
                        seen_agui_spec_tool_call_ids.insert(tool_call_id.clone());
                        tool_name_by_id.insert(tool_call_id, tool);
                    }
                    uar::domain::events::NormalizedEvent::RunDone { .. }
                    | uar::domain::events::NormalizedEvent::RunDoneWithUsage { .. }
                    | uar::domain::events::NormalizedEvent::Error { .. }
                    | uar::domain::events::NormalizedEvent::Cancelled { .. } => terminal_already_seen = true,
                    _ => {}
                }
            }

            // A source event may expand into several SSE frames. Give each a
            // stable ordinal so reconnecting between frames loses none and
            // does not repeat the already-rendered prefix of that source event.
            macro_rules! emit_chat_frame {
                ($frame:expr, $id:expr, $ordinal:ident) => {{
                    let ordinal = $ordinal.next().expect("SSE frame index space exhausted");
                    if cursor.is_none_or(|cursor| cursor.precedes($id, ordinal)) {
                        let frame = $frame;
                        let frame = frame.id(format!("{}:{ordinal}:{cursor_format}", $id));
                        yield Ok::<Event, std::convert::Infallible>(frame);
                    }
                }};
            }

            macro_rules! process_stream_event {
                ($stream_event:expr) => {{
                    let stream_event = $stream_event;
                    let source_event_id = stream_event.id;
                    let mut frame_ordinal = 0_usize..;
                    let event_id = stream_event.id.to_string();
                    let normalized_event = stream_event.event;
                    if matches!(&normalized_event, uar::domain::events::NormalizedEvent::Error { code, .. }
                        if code == KnowledgeBlocked::CODE || code == PublicReadRefusal::ToolOutcomeUnknown.code())
                    {
                        let reason = PublicReadRefusal::for_run(&state.run_manager, &stream_user_ctx, &run_id).await;
                        for frame in chat_refusal_frames(&run_id, &req.stream_mode, reason) {
                            yield Ok::<Event, std::convert::Infallible>(frame);
                        }
                        return;
                    }
                    if let uar::domain::events::NormalizedEvent::Error { code, message, .. } = &normalized_event
                        && code == "STREAM_GAP"
                    {
                        let openai = json!({"error":{"type":"server_error","code":code,"message":message}});
                        for frame in chat_error_frames(&req.stream_mode, &normalized_event, openai) {
                            yield Ok::<Event, std::convert::Infallible>(frame);
                        }
                        return;
                    }

                    if emit_agui_chunks
                        && let Some((event_name, payload)) = to_agui_event(&normalized_event)
                    {
                        let payload_json =
                            serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
                        let agui_event = Event::default()
                            .event(event_name)

                            .data(payload_json);
                        emit_chat_frame!(agui_event, source_event_id, frame_ordinal);
                    }

                    // Official AG-UI spec-vocabulary events (CH-21/CH-18) —
                    // independent mode from the legacy agui.* names above, so
                    // existing `agui`/`dual` consumers see no change.
                    if emit_agui_spec_chunks {
                        let spec_run_id = match &normalized_event {
                            uar::domain::events::NormalizedEvent::RunStart { run_id, .. }
                            | uar::domain::events::NormalizedEvent::ChatDelta { run_id, .. }
                            | uar::domain::events::NormalizedEvent::ThinkingDelta { run_id, .. }
                            | uar::domain::events::NormalizedEvent::ReasoningDelta { run_id, .. }
                            | uar::domain::events::NormalizedEvent::RunDone { run_id }
                            | uar::domain::events::NormalizedEvent::RunDoneWithUsage { run_id, .. }
                            | uar::domain::events::NormalizedEvent::Error { run_id, .. }
                            | uar::domain::events::NormalizedEvent::Cancelled { run_id, .. } => Some(run_id.as_str()),
                            _ => None,
                        };
                        if matches!(&normalized_event, uar::domain::events::NormalizedEvent::ChatDelta { .. })
                            && !agui_spec_text_started
                        {
                            agui_spec_text_started = true;
                            let run_id = spec_run_id.unwrap_or_default();
                            let payload = enrich_agui_spec_payload(
                                "TEXT_MESSAGE_START",
                                serde_json::json!({
                                    "messageId": format!("{run_id}:assistant"),
                                    "role": "assistant",
                                    "threadId": run_id,
                                    "runId": run_id,
                                }),
                                &event_id,
                                0,
                            );
                            emit_chat_frame!(Event::default()
                                .event("TEXT_MESSAGE_START")

                                .data(payload.to_string()), source_event_id, frame_ordinal);
                        }
                        if matches!(&normalized_event,
                            uar::domain::events::NormalizedEvent::ThinkingDelta { .. }
                            | uar::domain::events::NormalizedEvent::ReasoningDelta { .. })
                            && !agui_spec_reasoning_started
                        {
                            agui_spec_reasoning_started = true;
                            let run_id = spec_run_id.unwrap_or_default();
                            for (ordinal, (name, payload)) in [
                                ("REASONING_START", serde_json::json!({
                                    "type": "REASONING_START", "profile": "uar.agui/1",
                                    "threadId": run_id, "runId": run_id,
                                })),
                                ("REASONING_MESSAGE_START", serde_json::json!({
                                    "type": "REASONING_MESSAGE_START", "profile": "uar.agui/1",
                                    "messageId": format!("{run_id}:reasoning"), "role": "reasoning",
                                    "threadId": run_id, "runId": run_id,
                                })),
                            ].into_iter().enumerate() {
                                let payload = enrich_agui_spec_payload(name, payload, &event_id, ordinal as u64);
                                emit_chat_frame!(Event::default().event(name).data(payload.to_string()), source_event_id, frame_ordinal);
                            }
                        }
                        if matches!(&normalized_event,
                            uar::domain::events::NormalizedEvent::RunDone { .. }
                            | uar::domain::events::NormalizedEvent::RunDoneWithUsage { .. }
                            | uar::domain::events::NormalizedEvent::Error { .. }
                            | uar::domain::events::NormalizedEvent::Cancelled { .. })
                        {
                            let run_id = spec_run_id.unwrap_or_default();
                            if agui_spec_text_started {
                                let payload = enrich_agui_spec_payload(
                                    "TEXT_MESSAGE_END",
                                    serde_json::json!({
                                        "messageId": format!("{run_id}:assistant"),
                                        "threadId": run_id,
                                        "runId": run_id,
                                    }),
                                    &event_id,
                                    0,
                                );
                                emit_chat_frame!(Event::default()
                                    .event("TEXT_MESSAGE_END")

                                    .data(payload.to_string()), source_event_id, frame_ordinal);
                            }
                            if agui_spec_reasoning_started {
                                for (offset, (name, payload)) in [
                                    ("REASONING_MESSAGE_END", serde_json::json!({
                                        "type": "REASONING_MESSAGE_END", "profile": "uar.agui/1",
                                        "messageId": format!("{run_id}:reasoning"),
                                        "threadId": run_id, "runId": run_id,
                                    })),
                                    ("REASONING_END", serde_json::json!({
                                        "type": "REASONING_END", "profile": "uar.agui/1",
                                        "threadId": run_id, "runId": run_id,
                                    })),
                                ].into_iter().enumerate() {
                                    let payload = enrich_agui_spec_payload(
                                        name, payload, &event_id, offset as u64 + 1,
                                    );
                                    emit_chat_frame!(Event::default().event(name).data(payload.to_string()), source_event_id, frame_ordinal);
                                }
                            }
                        }
                        // TOOL_CALL_START has no dedicated NormalizedEvent of
                        // its own — UAR's ToolDelta/ToolStart map to
                        // TOOL_CALL_ARGS/TOOL_CALL_END (see to_agui_spec_event).
                        // Synthesize START the first time a tool_call_id is
                        // seen, so agui_spec consumers get the full
                        // START/ARGS/END lifecycle the AG-UI spec expects.
                        let tool_call_start_info: Option<(String, Option<i64>, Option<String>)> =
                            match &normalized_event {
                                uar::domain::events::NormalizedEvent::ToolDelta {
                                    call_index,
                                    tool_call_id,
                                    ..
                                } => Some((tool_call_id.clone(), Some(*call_index as i64), None)),
                                uar::domain::events::NormalizedEvent::ToolStart {
                                    call_index,
                                    tool_call_id,
                                    tool,
                                    ..
                                } => Some((
                                    tool_call_id.clone(),
                                    Some(*call_index as i64),
                                    Some(tool.clone()),
                                )),
                                _ => None,
                            };
                        if let Some((tool_call_id, call_index, tool_name)) = tool_call_start_info
                            && seen_agui_spec_tool_call_ids.insert(tool_call_id.clone())
                        {
                            let start_payload = serde_json::json!({
                                "type": "TOOL_CALL_START",
                                "profile": "uar.agui/1",
                                "toolCallId": tool_call_id,
                                "toolCallName": tool_name.unwrap_or_else(|| format!("tool-{call_index:?}")),
                            });
                            let start_payload = enrich_agui_spec_payload(
                                "TOOL_CALL_START", start_payload, &event_id, 0,
                            );
                            let start_json = serde_json::to_string(&start_payload)
                                .unwrap_or_else(|_| "{}".to_string());
                            emit_chat_frame!(Event::default()
                                .event("TOOL_CALL_START")

                                .data(start_json), source_event_id, frame_ordinal);
                        }

                        if let Some((event_name, payload)) = to_agui_spec_event(&normalized_event) {
                            let payload = enrich_agui_spec_payload(
                                event_name, payload, &event_id, 8,
                            );
                            let payload_json = serde_json::to_string(&payload)
                                .unwrap_or_else(|_| "{}".to_string());
                            let agui_spec_event = Event::default()
                                .event(event_name)

                                .data(payload_json);
                            emit_chat_frame!(agui_spec_event, source_event_id, frame_ordinal);
                        }
                    }

                    // Emit runtime entity events alongside agui events.
                    // These feed the Runtime Console (Cockpit/Runs/Approvals) via
                    // the frontend's ingestRuntimeEvent() path. Always emitted
                    // when the event has a runtime entity mapping — independent
                    // of stream_mode — so the Console is populated even in
                    // openai-only mode clients.
                    if let Some((rt_event_name, rt_payload)) = to_runtime_entity_event(&normalized_event) {
                        let rt_json =
                            serde_json::to_string(&rt_payload).unwrap_or_else(|_| "{}".to_string());
                        let rt_event = Event::default()
                            .event(rt_event_name)

                            .data(rt_json);
                        emit_chat_frame!(rt_event, source_event_id, frame_ordinal);
                    }

                    let mut should_stop = false;
                    match normalized_event {
                        uar::domain::events::NormalizedEvent::ChatDelta { ref text_delta, .. } => {
                            assistant_text_for_capture.push_str(text_delta);
                            let text_delta = text_delta.clone();
                            if emit_openai_chunks {
                                let chunk = OpenAiChunk {
                                    id: stream_completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: stream_model_name.clone(),
                                    choices: vec![OpenAiChunkChoice {
                                        index: 0,
                                        delta: OpenAiDelta {
                                            role: None,
                                            content: Some(text_delta),
                                            tool_calls: None,
                                            tool_results: None,
                                            skills: None,
                                            context_updates: None,
                                        },
                                        finish_reason: None,
                                    }],
                                };
                                let json =
                                    serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                            }
                        }
                        uar::domain::events::NormalizedEvent::SkillActivated {
                            skill_id,
                            title,
                            selection_method,
                            ..
                        } => {
                            if emit_openai_chunks {
                                let chunk = OpenAiChunk {
                                    id: stream_completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: stream_model_name.clone(),
                                    choices: vec![OpenAiChunkChoice {
                                        index: 0,
                                        delta: OpenAiDelta {
                                            role: None,
                                            content: None,
                                            tool_calls: None,
                                            tool_results: None,
                                            skills: Some(vec![OpenAiDeltaSkill {
                                                id: skill_id,
                                                title,
                                                selection_method,
                                            }]),
                                            context_updates: None,
                                        },
                                        finish_reason: None,
                                    }],
                                };
                                let json =
                                    serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                            }
                        }
                        uar::domain::events::NormalizedEvent::ContextAction(action) => {
                            if emit_openai_chunks {
                                let chunk = OpenAiChunk {
                                    id: stream_completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: stream_model_name.clone(),
                                    choices: vec![OpenAiChunkChoice {
                                        index: 0,
                                        delta: OpenAiDelta {
                                            role: None,
                                            content: None,
                                            tool_calls: None,
                                            tool_results: None,
                                            skills: None,
                                            context_updates: Some(vec![OpenAiDeltaContextUpdate {
                                                strategy: action.strategy,
                                                messages_removed: action.messages_removed,
                                                tokens_saved: action.tokens_saved,
                                                was_applied: action.was_applied,
                                                summary_generated: action.summary_generated,
                                            }]),
                                        },
                                        finish_reason: None,
                                    }],
                                };
                                let json =
                                    serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                            }
                        }
                        uar::domain::events::NormalizedEvent::ToolDelta {
                            call_index,
                            tool_call_id,
                            delta,
                            ..
                        } => {
                            if emit_openai_chunks {
                                let arguments_delta = match delta {
                                    serde_json::Value::String(s) => s,
                                    other => other.to_string(),
                                };
                                let tool_name = tool_name_by_id.get(&tool_call_id).cloned();
                                let chunk = OpenAiChunk {
                                    id: stream_completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: stream_model_name.clone(),
                                    choices: vec![OpenAiChunkChoice {
                                        index: 0,
                                        delta: OpenAiDelta {
                                            role: None,
                                            content: None,
                                            tool_calls: Some(vec![OpenAiDeltaToolCall {
                                                index: call_index,
                                                id: Some(tool_call_id),
                                                call_type: Some("function"),
                                                function: OpenAiDeltaToolCallFunction {
                                                    name: tool_name,
                                                    arguments: Some(arguments_delta),
                                                },
                                            }]),
                                            tool_results: None,
                                            skills: None,
                                            context_updates: None,
                                        },
                                        finish_reason: None,
                                    }],
                                };
                                let json =
                                    serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                            }
                        }
                        uar::domain::events::NormalizedEvent::ToolStart {
                            call_index,
                            tool_call_id,
                            tool,
                            input,
                            ..
                        } => {
                            tool_name_by_id.insert(tool_call_id.clone(), tool.clone());
                            if emit_openai_chunks {
                                let chunk = OpenAiChunk {
                                    id: stream_completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: stream_model_name.clone(),
                                    choices: vec![OpenAiChunkChoice {
                                        index: 0,
                                        delta: OpenAiDelta {
                                            role: None,
                                            content: None,
                                            tool_calls: Some(vec![OpenAiDeltaToolCall {
                                                index: call_index,
                                                id: Some(tool_call_id),
                                                call_type: Some("function"),
                                                function: OpenAiDeltaToolCallFunction {
                                                    name: Some(tool),
                                                    arguments: Some(input.to_string()),
                                                },
                                            }]),
                                            tool_results: None,
                                            skills: None,
                                            context_updates: None,
                                        },
                                        finish_reason: None,
                                    }],
                                };
                                let json =
                                    serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                            }
                        }
                        uar::domain::events::NormalizedEvent::ToolEnd {
                            call_index,
                            tool_call_id,
                            tool,
                            output,
                            ok,
                            ..
                        } => {
                            if emit_openai_chunks {
                                let chunk = OpenAiChunk {
                                    id: stream_completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: stream_model_name.clone(),
                                    choices: vec![OpenAiChunkChoice {
                                        index: 0,
                                        delta: OpenAiDelta {
                                            role: None,
                                            content: None,
                                            tool_calls: None,
                                            tool_results: Some(vec![OpenAiDeltaToolResult {
                                                index: call_index,
                                                id: tool_call_id,
                                                name: tool,
                                                content: output.to_string(),
                                                success: ok,
                                            }]),
                                            skills: None,
                                            context_updates: None,
                                        },
                                        finish_reason: None,
                                    }],
                                };
                                let json =
                                    serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                            }
                        }
                        done @ (uar::domain::events::NormalizedEvent::RunDone { .. }
                        | uar::domain::events::NormalizedEvent::RunDoneWithUsage { .. }) => {
                            // Capture and response correction have no source-lineage storage.
                            // Only independent text may leave the run for these background consumers.
                            let independent_text = !resuming && !assistant_text_for_capture.is_empty()
                                && state.run_manager.get_run_for_context(&stream_user_ctx, &run_id)
                                    .await.is_some_and(|run| !RunManager::run_uses_knowledge(&run));
                            // --- Memory: lifecycle-owned post-stream capture ---
                            if independent_text && req_memory_enabled {
                                if let Some(ref svc) = stream_memory_service {
                                    if !assistant_text_for_capture.is_empty() {
                                        let msgs = vec![
                                            ConversationMessage { role: "user".into(), content: user_text_for_capture.clone() },
                                            ConversationMessage { role: "assistant".into(), content: assistant_text_for_capture.clone() },
                                        ];
                                        let svc2 = Arc::clone(svc);
                                        let ctx2 = stream_user_ctx.clone();
                                        let aid = stream_agent_id.clone();
                                        let sid = stream_session_id.clone();
                                        let mgr = Arc::clone(&state.run_manager);
                                        let rid = run_id.clone();
                                        let admission = match svc2.capture_admission(&ctx2).await {
                                            Ok(admission) => admission,
                                            Err(_) => {
                                                tracing::warn!("Memory capture policy unavailable; capture not queued");
                                                None
                                            }
                                        };
                                        let scope = mgr.lifecycle_scope();
                                        if let Err(error) = scope.spawn("memory-auto-capture", async move {
                                            let captured = auto_capture::capture_from_stream_end(
                                                &svc2, &msgs, &ctx2, &aid, &sid, admission,
                                            ).await;
                                            for mem in captured {
                                                let memory_id = mem.id
                                                    .as_ref()
                                                    .map(|id| {
                                                        serde_json::to_value(id)
                                                            .ok()
                                                            .and_then(|v| v.as_str().map(str::to_string))
                                                            .unwrap_or_default()
                                                    })
                                                    .unwrap_or_default();
                                                mgr.emit_to_run(
                                                    &rid,
                                                    uar::domain::events::NormalizedEvent::MemoryMutation {
                                                        run_id: rid.clone(),
                                                        operation: "created".to_string(),
                                                        memory_id,
                                                        content: mem.content.clone(),
                                                        scope: format!("{:?}", mem.scope).to_lowercase(),
                                                        memory_type: format!("{:?}", mem.memory_type).to_lowercase(),
                                                    },
                                                ).await;
                                            }
                                            Ok(())
                                        }) { tracing::warn!(%error, "Memory capture admission closed"); }
                                    }
                                }
                            }

                            // --- Response quality: sycophancy detection (fire-and-forget,
                            // post-stream; sync rule-based, no LLM call, no added latency) ---
                            #[cfg(feature = "response-quality")]
                            if independent_text {
                                let sycophancy_cfg = state.config.sycophancy.clone();
                                let mgr = Arc::clone(&state.run_manager);
                                let rid = run_id.clone();
                                let text = assistant_text_for_capture.clone();
                                let correction_state = state.clone();
                                let correction_user = stream_user_ctx.clone();
                                let correction_model = stream_model_name.clone();
                                let correction_session = stream_session_id.clone();
                                let scope = mgr.lifecycle_scope();
                                if let Err(error) = scope.spawn("response-quality", async move {
                                    let Some(outcome) = uar::quality::detect(&sycophancy_cfg, &text)
                                    else {
                                        return Ok(());
                                    };
                                    uar::telemetry::metrics::record_sycophancy_score(f64::from(
                                        outcome.score,
                                    ));
                                    if outcome.flagged {
                                        uar::telemetry::metrics::record_sycophancy_flagged();
                                        tracing::warn!(
                                            run_id = %rid,
                                            score = outcome.score,
                                            has_critical = outcome.has_critical,
                                            "Response flagged by sycophancy detection"
                                        );
                                        mgr.emit_to_run(
                                            &rid,
                                            uar::domain::events::NormalizedEvent::SycophancyFlagged {
                                                run_id: rid.clone(),
                                                sycophancy_score: outcome.score,
                                                has_critical: outcome.has_critical,
                                                correction_mandatory: outcome.correction_mandatory,
                                                classifications: outcome.classifications,
                                            },
                                        )
                                        .await;

                                        // Opt-in corrective pass (post-stream, single shot):
                                        // rewrite the flagged response and emit it as a
                                        // follow-up. Never delays the original stream.
                                        if sycophancy_cfg.auto_correct && !sycophancy_cfg.log_only {
                                            let Some((provider, model)) = correction_model.split_once('/') else {
                                                tracing::warn!(run_id = %rid, "Response correction model is unavailable");
                                                return Ok(());
                                            };
                                            let config = match authorized_http_model(
                                                &correction_state, Some(&correction_user), provider, model,
                                                Some(&correction_session),
                                            ).await {
                                                Ok(config) => config,
                                                Err((_, code)) => {
                                                    tracing::warn!(run_id = %rid, category = code, "Response correction credential admission refused");
                                                    return Ok(());
                                                }
                                            };
                                            let orchestrator = match Orchestrator::new(
                                                config, Arc::new(McpRegistry::empty()), Arc::new(NativeSkillRegistry::new()),
                                            ) {
                                                Ok(orchestrator) => orchestrator,
                                                Err(_) => {
                                                    tracing::warn!(run_id = %rid, "Response correction client construction failed");
                                                    return Ok(());
                                                }
                                            };
                                            match orchestrator
                                                .chat_non_streaming(
                                                    uar::quality::correction_messages(&text),
                                                )
                                                .await
                                            {
                                                Ok(corrected) if !corrected.trim().is_empty() => {
                                                    mgr.emit_to_run(
                                                        &rid,
                                                        uar::domain::events::NormalizedEvent::SycophancyCorrected {
                                                            run_id: rid.clone(),
                                                            corrected_text: corrected,
                                                        },
                                                    )
                                                    .await;
                                                }
                                                Ok(_) => tracing::warn!(
                                                    run_id = %rid,
                                                    "Sycophancy auto-correct produced empty output"
                                                ),
                                                Err(_) => tracing::warn!(
                                                    run_id = %rid,
                                                    "Sycophancy auto-correct failed"
                                                ),
                                            }
                                        }
                                    }
                                    Ok(())
                                }) { tracing::warn!(%error, "Response quality admission closed"); }
                            }

                            if emit_openai_chunks {
                                let final_chunk = OpenAiChunk {
                                    id: stream_completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: stream_model_name.clone(),
                                    choices: vec![OpenAiChunkChoice {
                                        index: 0,
                                        delta: OpenAiDelta::default(),
                                        finish_reason: Some("stop"),
                                    }],
                                };
                                // Keep usage on the existing stop frame so replay ordinals stay stable.
                                let terminal = OpenAiTerminalChunk {
                                    chunk: final_chunk,
                                    usage: uar::api::openai::usage::from_run_done(&done),
                                };
                                let json = serde_json::to_string(&terminal)
                                    .unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                                emit_chat_frame!(Event::default().data("[DONE]"), source_event_id, frame_ordinal);
                            }
                            should_stop = true;
                        }
                        uar::domain::events::NormalizedEvent::Error { message, .. } => {
                            if emit_openai_chunks {
                                let payload = json!({
                                    "error": {
                                        "message": message,
                                        "type": "server_error"
                                    }
                                });
                                let json = serde_json::to_string(&payload)
                                    .unwrap_or_else(|_| "{}".to_string());
                                emit_chat_frame!(Event::default().data(json), source_event_id, frame_ordinal);
                                emit_chat_frame!(Event::default().data("[DONE]"), source_event_id, frame_ordinal);
                            }
                            should_stop = true;
                        }
                        uar::domain::events::NormalizedEvent::Cancelled { .. } => {
                            if emit_openai_chunks {
                                emit_chat_frame!(Event::default().data(json!({
                                    "error": {"message": "Run cancelled", "type": "cancelled"}
                                }).to_string()), source_event_id, frame_ordinal);
                                emit_chat_frame!(Event::default().data("[DONE]"), source_event_id, frame_ordinal);
                            }
                            should_stop = true;
                        }
                        _ => {}
                    }
                    should_stop
                }};
            }

            let mut stop_stream = terminal_already_seen;
            for replay_event in replay {
                if process_stream_event!(replay_event) {
                    stop_stream = true;
                    break;
                }
            }

            if !stop_stream {
                futures::pin_mut!(live);
                while let Some(event) = live.next().await {
                    if process_stream_event!(event) {
                        break;
                    }
                }
            }
        };

        let blocked_run_id = response_run_id.clone();
        let stream = guard_public_frames(
            stream, release_manager, release_user, response_run_id.clone(),
            move |reason| chat_refusal_frames(&blocked_run_id, &release_mode, reason),
        );
        let mut response = Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response();
        response.headers_mut().insert(
            HeaderName::from_static("x-uar-session-id"),
            HeaderValue::from_str(&response_session_id)
                .unwrap_or_else(|_| HeaderValue::from_static("invalid")),
        );
        response.headers_mut().insert(
            HeaderName::from_static("x-uar-run-id"),
            HeaderValue::from_str(&response_run_id)
                .unwrap_or_else(|_| HeaderValue::from_static("invalid")),
        );
        if let Ok(cookie) = HeaderValue::from_str(&format!(
            "uar_session_id={response_session_id}; Path=/; HttpOnly; SameSite=Lax"
        )) {
            response.headers_mut().append(header::SET_COOKIE, cookie);
        }
        return response;
    }

    let mut assistant_text = String::new();
    let mut usage: Option<serde_json::Value> = None;
    let events = futures::stream::iter(history).chain(live);
    let wait_result = timeout(
        Duration::from_millis(response_timeout_ms.expect("non-streaming requests start a new run")),
        async {
            futures::pin_mut!(events);
            while let Some(event) = events.next().await {
                match event.event {
                    uar::domain::events::NormalizedEvent::ChatDelta { text_delta, .. } => {
                        assistant_text.push_str(&text_delta);
                    }
                    done @ (uar::domain::events::NormalizedEvent::RunDone { .. }
                    | uar::domain::events::NormalizedEvent::RunDoneWithUsage { .. }) => {
                        usage = uar::api::openai::usage::from_run_done(&done);
                        return Ok(());
                    }
                    uar::domain::events::NormalizedEvent::Cancelled { usage: cancel_usage, .. } => {
                        if let Some(u) = cancel_usage {
                            usage = uar::api::openai::usage::from_usage(&u);
                        }
                        return Ok(());
                    }
                    uar::domain::events::NormalizedEvent::Error { code, message, .. } => {
                        return Err((code, message));
                    }
                    _ => {}
                }
            }
            Err(("stream_closed".to_owned(), "Stream closed".to_owned()))
        },
    ).await;

    let (release_source, mut release_lease) = match checked_public_run(&state.run_manager, &user_ctx, &run_id).await {
        Ok(allowed) => allowed,
        Err(error) => return chat_read_failure(error, openai_refusal),
    };
    match wait_result {
        Ok(Ok(())) => {}
        Ok(Err((code, _))) if code == KnowledgeBlocked::CODE || code == PublicReadRefusal::ToolOutcomeUnknown.code() => {
            return refusal_response(PublicReadRefusal::for_run(&state.run_manager, &user_ctx, &run_id).await, openai_refusal);
        }
        Ok(Err((code, message))) if code == "STREAM_GAP" => {
            return openai_error_response(StatusCode::CONFLICT, &message, Some(&code));
        }
        Ok(Err((_, msg))) => {
            let response = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": {
                        "message": msg,
                        "type": "server_error"
                    }
                })),
            )
                .into_response();
            return guard_chat_json(response, Arc::clone(&state.run_manager), user_ctx, release_source, release_lease, None, openai_refusal);
        }
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({
                    "error": {
                        "message": "Timed out waiting for model response",
                        "type": "timeout_error"
                    }
                })),
            )
                .into_response();
        }
    }

    let mut fallback = None;
    if assistant_text.trim().is_empty()
        && let Ok(owner_key) = user_ctx.session_owner_key()
        && let Some(session) = state.sessions.get_for_user(&session_id, &owner_key)
    {
        let session = session.detached_copy();
        if let Some(last_assistant) = session.history()
            .into_iter()
            .rev()
            .find(|m| matches!(m.role, crate::llm::MessageRole::Assistant))
        {
            let blocked = state.run_manager
                .blocked_session_knowledge_under_lease(&user_ctx, &session, &mut release_lease)
                .await;
            if blocked.contains(&last_assistant.message_id) {
                return refusal_response(PublicReadRefusal::for_run(&state.run_manager, &user_ctx, &run_id).await, openai_refusal);
            }
            assistant_text = last_assistant.content.to_string();
            fallback = Some((session, last_assistant.message_id));
        }
    }

    let body = OpenAiChatCompletionResponse {
        id: completion_id,
        object: "chat.completion",
        created,
        model: model_name,
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiAssistantMessage {
                role: "assistant",
                content: assistant_text,
            },
            finish_reason: "stop".to_string(),
        }],
        usage,
        session_id: session_id.clone(),
    };

    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        HeaderName::from_static("x-uar-session-id"),
        HeaderValue::from_str(&session_id).unwrap_or_else(|_| HeaderValue::from_static("invalid")),
    );
    if let Ok(cookie) = HeaderValue::from_str(&format!(
        "uar_session_id={session_id}; Path=/; HttpOnly; SameSite=Lax"
    )) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    guard_chat_json(
        response, Arc::clone(&state.run_manager), user_ctx, release_source, release_lease, fallback, openai_refusal,
    )
}

#[cfg(test)]
mod tests;
