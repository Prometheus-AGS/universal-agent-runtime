#[path = "client_tools/surreal.rs"]
mod client_tools;
use crate::uar::persistence::knowledge_namespace::KnowledgeNamespace;
#[path = "a2a_bindings/surreal.rs"]
mod a2a_bindings;
#[path = "a2ui_actions/surreal.rs"]
mod a2ui_actions;
#[path = "accounting/surreal.rs"]
mod accounting_records;
#[path = "accounting_remote_grants/surreal.rs"]
mod accounting_remote_grants;
#[path = "agui_runs/surreal.rs"]
mod agui_runs;
#[path = "mcp_elicitations/surreal.rs"]
mod mcp_elicitations;
#[path = "run_history/surreal.rs"]
mod run_history;
#[path = "supervisor/surreal.rs"]
mod supervisor_records;
use crate::uar::persistence::accounting;
#[path = "ingestion_records/surreal.rs"]
mod ingestion_records;
use crate::uar::persistence::ingestion_records::{IngestionJob, IngestionPublication};
#[path = "surreal_host.rs"]
mod host;
pub use host::HostSurrealBackend;
#[path = "approval_records/surreal.rs"]
mod approval_records;
#[path = "checkpoint_records/surreal.rs"]
mod checkpoint_records;
use crate::session::Session;
use crate::uar::a2ui::presentations::{Presentation, PresentationDraft};
use crate::uar::domain::knowledge::{
    DocumentStatus, KnowledgeBase, KnowledgeChunk, KnowledgeDocument, KnowledgeMatch,
};
use crate::uar::domain::prompt_caching::UserPromptCachingSettings;
use crate::uar::domain::skills::{Skill, SkillMatch};
use crate::uar::persistence::agent_instances::{AgentInstanceRecord, AgentInstanceStoreError};
use crate::uar::persistence::agent_threads::{
    self, AgentThreadStoreError, CanonicalReceiptStoreError, CanonicalToolReceipt,
    PersistedAgentThread,
};
use crate::uar::persistence::approval_decisions::ApprovalRecord;
use crate::uar::persistence::channel_observers::{
    ChannelInboxEntry, ChannelObserverStoreError, ChannelProjectionClass, ChannelSubscription,
};
use crate::uar::persistence::observers::{
    ObserverOccurrence, ObserverOccurrenceBounds, ObserverStoreError, ObserverSubscription,
};
use crate::uar::persistence::presentations::{self, PresentationStoreError};
use crate::uar::persistence::tool_admission::ToolAdmissionEvidence;
use crate::uar::persistence::{DurableStoreEligibility, PersistenceLayer};
use crate::uar::runtime::thread::{AgentEdge, AgentThread};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::FutureExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::panic::AssertUnwindSafe;
use std::path::{Component, Path, PathBuf};
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::opt::auth::{Database, Namespace, Root};

/// The connection shape UAR selected before it opens a SurrealDB client.
///
/// This is deliberately shared by connection setup, persistence diagnostics,
/// and lifecycle ownership. Callers must not re-parse the raw configuration
/// string, because a case-normalized scheme and a filesystem path have
/// different normalization rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurrealEndpoint {
    /// An in-process SurrealKV database at a normalized filesystem location.
    EmbeddedFile {
        engine: EmbeddedSurrealEngine,
        path: PathBuf,
    },
    /// An in-process transient database.
    EmbeddedMemory,
    /// A database reached through a network transport.
    Remote { url: String },
    /// An engine selected and retained by an embedding host.
    HostBorrowed,
}

/// The engine identity selected for an embedded endpoint.
///
/// `RocksDbAlias` records the accepted historical spelling. UAR currently
/// resolves that spelling through SurrealKV; it is not evidence of a
/// host-provided RocksDB engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedSurrealEngine {
    SurrealKv,
    RocksDbAlias,
}

impl SurrealEndpoint {
    /// Parse a configured endpoint once, preserving path case while normalizing
    /// case-insensitive URI schemes and historic aliases.
    pub fn parse(connection_string: &str) -> Self {
        let trimmed = connection_string.trim();
        let (scheme, remainder) = match trimmed.split_once("://") {
            Some((scheme, remainder)) => (Some(scheme.to_ascii_lowercase()), Some(remainder)),
            None => (None, None),
        };

        match scheme.as_deref() {
            Some("rocksdb") => Self::EmbeddedFile {
                engine: EmbeddedSurrealEngine::RocksDbAlias,
                path: PathBuf::from(remainder.unwrap_or_default()),
            },
            Some("surrealkv") => Self::EmbeddedFile {
                engine: EmbeddedSurrealEngine::SurrealKv,
                path: PathBuf::from(remainder.unwrap_or_default()),
            },
            Some("mem") | Some("memory") => Self::EmbeddedMemory,
            Some("http") => Self::Remote {
                url: format!("ws://{}", remainder.unwrap_or_default()),
            },
            Some("https") => Self::Remote {
                url: format!("wss://{}", remainder.unwrap_or_default()),
            },
            Some("ws") | Some("wss") => Self::Remote {
                url: format!(
                    "{}://{}",
                    scheme.as_deref().unwrap_or_default(),
                    remainder.unwrap_or_default()
                ),
            },
            Some(_) => Self::Remote {
                url: format!(
                    "{}://{}",
                    scheme.as_deref().unwrap_or_default(),
                    remainder.unwrap_or_default()
                ),
            },
            None => match trimmed.to_ascii_lowercase().as_str() {
                "memory" | "mem" => Self::EmbeddedMemory,
                "surrealkv" => Self::EmbeddedFile {
                    engine: EmbeddedSurrealEngine::SurrealKv,
                    path: PathBuf::new(),
                },
                "rocksdb" => Self::EmbeddedFile {
                    engine: EmbeddedSurrealEngine::RocksDbAlias,
                    path: normalize_path("./data/uar.db"),
                },
                _ => Self::EmbeddedFile {
                    engine: EmbeddedSurrealEngine::SurrealKv,
                    path: normalize_path(trimmed),
                },
            },
        }
    }

    /// The endpoint string consumed by the pinned SurrealDB SDK.
    pub fn connection_string(&self) -> String {
        match self {
            Self::EmbeddedFile { path, .. } => format!("surrealkv://{}", path.display()),
            Self::EmbeddedMemory => "mem://".to_string(),
            Self::Remote { url } => url.clone(),
            Self::HostBorrowed => "host://borrowed".to_string(),
        }
    }

    /// Filesystem identity when this endpoint owns an embedded directory.
    ///
    /// Existing ancestors are canonicalized to detect aliases. The remaining
    /// suffix is normalized lexically so startup can reject a known shared
    /// path before either embedded engine opens it.
    pub fn path_identity(&self) -> Option<PathBuf> {
        let Self::EmbeddedFile { path, .. } = self else {
            return None;
        };
        Some(existing_ancestor_identity(path))
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }
}

fn normalize_path(path: &str) -> PathBuf {
    let path = Path::new(path);
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn existing_ancestor_identity(path: &Path) -> PathBuf {
    let mut ancestor = path;
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            return normalize_path(path.to_string_lossy().as_ref());
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return normalize_path(path.to_string_lossy().as_ref());
        };
        ancestor = parent;
    }

    let mut identity = std::fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
    for component in suffix.iter().rev() {
        identity.push(component);
    }
    identity
}

/// Who is allowed to close the underlying database client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceOwnership {
    OwnedEmbedded,
    OwnedRemote,
    BorrowedHost,
}

/// The acknowledged result of releasing a persistence scope.
///
/// Local resource release and uncertain remote durable work stay distinct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceCloseReport {
    pub ownership: PersistenceOwnership,
    pub scope_released: bool,
    pub local_connection_released: bool,
    pub engine_close_acknowledged: bool,
    pub remote_durability_unresolved: bool,
    pub failure: Option<String>,
}

impl PersistenceCloseReport {
    fn borrowed() -> Self {
        Self {
            ownership: PersistenceOwnership::BorrowedHost,
            scope_released: true,
            local_connection_released: false,
            engine_close_acknowledged: false,
            remote_durability_unresolved: false,
            failure: None,
        }
    }
}

#[derive(Debug)]
pub struct SurrealDbProvider {
    db: Surreal<Any>,
    endpoint: SurrealEndpoint,
    ownership: PersistenceOwnership,
    durable_instances: bool,
    durable_store_eligibility: DurableStoreEligibility,
    catalog_storage_backend: &'static str,
    remote_requires_durability_attestation: bool,
    session_changes: tokio::sync::watch::Sender<u64>,
    // Owned SurrealKV admission and usage writes share mutable scope rows.
    accounting_write_guard: Option<tokio::sync::Mutex<()>>,
}

impl SurrealDbProvider {
    /// Connect to SurrealDB.
    ///
    /// For server endpoints (`ws://`, `wss://`, `http://`, `https://`) the
    /// caller may supply optional credentials. HTTP endpoints are normalized
    /// to the equivalent WebSocket endpoint so remote storage retains live-query
    /// support. When credentials are
    /// absent the defaults `root` / `root` are used, which matches a
    /// freshly-started SurrealDB server.  For embedded endpoints (SurrealKV,
    /// in-memory) authentication is not performed.
    pub async fn new(
        connection_string: &str,
        surreal_user: Option<&str>,
        surreal_pass: Option<&str>,
        surreal_ns: Option<&str>,
        surreal_db: Option<&str>,
    ) -> Result<Self> {
        Self::new_with_auth(
            connection_string,
            surreal_user,
            surreal_pass,
            None,
            surreal_ns,
            surreal_db,
        )
        .await
    }

    /// Connect using an explicit server-user authentication scope.
    pub async fn new_with_auth(
        connection_string: &str,
        surreal_user: Option<&str>,
        surreal_pass: Option<&str>,
        surreal_auth_level: Option<&str>,
        surreal_ns: Option<&str>,
        surreal_db: Option<&str>,
    ) -> Result<Self> {
        let endpoint = SurrealEndpoint::parse(connection_string);
        let connection_string = endpoint.connection_string();
        tracing::info!("Connecting to SurrealDB: {}", connection_string);

        let db = any::connect(&connection_string).await?;
        Self::initialize_retained(
            db,
            endpoint,
            surreal_user.map(str::to_owned),
            surreal_pass.map(str::to_owned),
            surreal_auth_level.map(str::to_owned),
            surreal_ns.map(str::to_owned),
            surreal_db.map(str::to_owned),
        )
        .await
    }

    /// Finish all work after client acquisition in a retained task. This keeps
    /// an embedded engine or remote client owned until construction succeeds or
    /// its shutdown acknowledgement has completed, even when the caller drops
    /// its startup waiter.
    async fn initialize_retained(
        db: Surreal<Any>,
        endpoint: SurrealEndpoint,
        surreal_user: Option<String>,
        surreal_pass: Option<String>,
        surreal_auth_level: Option<String>,
        surreal_ns: Option<String>,
        surreal_db: Option<String>,
    ) -> Result<Self> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let initialized = AssertUnwindSafe(async {
                // Server-mode endpoints require signin before namespace/db selection.
                if endpoint.is_remote() {
                    let username = surreal_user.as_deref().unwrap_or("root").to_string();
                    let password = surreal_pass.as_deref().unwrap_or("root").to_string();
                    let namespace = surreal_ns.as_deref().unwrap_or("uar").to_string();
                    let database = surreal_db.as_deref().unwrap_or("uar").to_string();
                    match surreal_auth_level.as_deref().unwrap_or("root") {
                        "root" => {
                            db.signin(Root {
                                username: username.clone(),
                                password,
                            })
                            .await?;
                        }
                        "namespace" => {
                            db.signin(Namespace {
                                namespace,
                                username: username.clone(),
                                password,
                            })
                            .await?;
                        }
                        "database" => {
                            db.signin(Database {
                                namespace,
                                database,
                                username: username.clone(),
                                password,
                            })
                            .await?;
                        }
                        value => anyhow::bail!(
                            "unsupported SurrealDB authentication scope '{value}'; expected root, namespace, or database"
                        ),
                    }
                    tracing::info!("SurrealDB server signin completed as '{}'", username);
                }

                let ns = surreal_ns.as_deref().unwrap_or("uar");
                let database = surreal_db.as_deref().unwrap_or("uar");
                db.use_ns(ns).use_db(database).await?;
                tracing::info!("SurrealDB using ns='{}' db='{}'", ns, database);

                host::migrate(&db).await
            })
            .catch_unwind()
            .await;

            let result = match initialized {
                Ok(Ok(())) => Ok(Self::from_initialized_owned_client(db, endpoint)),
                Ok(Err(error)) => Err(shutdown_failed_owned_client(&db, error).await),
                Err(_) => Err(shutdown_failed_owned_client(
                    &db,
                    anyhow::anyhow!(
                        "SurrealDB provider initialization panicked after acquiring its client"
                    ),
                )
                .await),
            };

            // `send` returns the provider when the constructor waiter was
            // canceled. It has not reached the supervisor in that case, so
            // retain responsibility through the SDK shutdown acknowledgement.
            if let Err(result) = sender.send(result) {
                match result {
                    Ok(provider) => {
                        if let Err(error) = provider.db.shutdown().await {
                            tracing::error!(
                                error = %error,
                                "SurrealDB provider was undelivered and owned client shutdown failed"
                            );
                        }
                    }
                    Err(error) => tracing::error!(
                        error = %error,
                        "SurrealDB provider initialization failed after its waiter was canceled"
                    ),
                }
            }
        });

        receiver.await.map_err(|_| {
            anyhow::anyhow!(
                "SurrealDB provider initializer ended before reporting whether its client was released"
            )
        })?
    }

    fn from_initialized_owned_client(db: Surreal<Any>, endpoint: SurrealEndpoint) -> Self {
        tracing::info!("SurrealDB connected successfully");

        // A remote URI cannot establish persistence; the trusted supervisor
        // attests it before the shared C06/C07/C08 SQL stores become eligible.
        let local_durable = matches!(endpoint, SurrealEndpoint::EmbeddedFile { .. });
        let remote = endpoint.is_remote();
        let attested =
            std::env::var("UAR_REMOTE_SURREAL_DURABILITY_ATTESTED").is_ok_and(|value| value == "1");
        let durable_store_eligibility = if local_durable {
            DurableStoreEligibility::LocalDurable
        } else if remote && attested {
            DurableStoreEligibility::RemoteAttested
        } else if remote {
            DurableStoreEligibility::RemoteNotAttested
        } else {
            DurableStoreEligibility::UnsupportedBackend
        };
        let durable_instances = matches!(
            durable_store_eligibility,
            DurableStoreEligibility::LocalDurable | DurableStoreEligibility::RemoteAttested
        );
        let catalog_storage_backend = if remote {
            "surrealdb"
        } else if local_durable {
            "surrealkv"
        } else {
            "memory"
        };
        let (session_changes, _) = tokio::sync::watch::channel(0_u64);
        Self {
            db,
            ownership: if remote {
                PersistenceOwnership::OwnedRemote
            } else {
                PersistenceOwnership::OwnedEmbedded
            },
            endpoint,
            durable_instances,
            durable_store_eligibility,
            catalog_storage_backend,
            remote_requires_durability_attestation: remote && !attested,
            session_changes,
            accounting_write_guard: local_durable.then(|| tokio::sync::Mutex::new(())),
        }
    }

    /// Backend of the successfully initialized connection, without its endpoint.
    pub fn catalog_storage_backend(&self) -> &'static str {
        self.catalog_storage_backend
    }

    pub fn client(&self) -> Surreal<Any> {
        self.db.clone()
    }

    /// Observe retained transport loss for this provider's current SDK client.
    /// A loss asks the lifecycle supervisor to decide whether to reconnect; it
    /// never certifies the outcome of an interrupted remote mutation.
    pub fn subscribe_transport_state(
        &self,
    ) -> Result<tokio::sync::watch::Receiver<surrealdb::TransportState>> {
        self.db
            .subscribe_transport_state()
            .map_err(anyhow::Error::from)
    }

    /// The normalized endpoint selected for this provider.
    pub fn endpoint(&self) -> &SurrealEndpoint {
        &self.endpoint
    }

    /// The lifecycle authority for the database client.
    pub fn ownership(&self) -> PersistenceOwnership {
        self.ownership
    }

    pub fn is_owned(&self) -> bool {
        !matches!(self.ownership, PersistenceOwnership::BorrowedHost)
    }

    /// Release this provider's scope after all registered UAR users have
    /// drained. Borrowed clients remain open for their host.
    ///
    /// The pinned SDK patch supplies `Surreal::shutdown`, which closes admission
    /// across all SDK clones and resolves only after local engine cleanup has
    /// completed. Server composition owns the ordering of dependent workers.
    pub async fn close_scope(&self) -> PersistenceCloseReport {
        if matches!(self.ownership, PersistenceOwnership::BorrowedHost) {
            return PersistenceCloseReport::borrowed();
        }

        match self.db.shutdown().await {
            Ok(()) => PersistenceCloseReport {
                ownership: self.ownership,
                scope_released: true,
                local_connection_released: true,
                engine_close_acknowledged: matches!(
                    self.ownership,
                    PersistenceOwnership::OwnedEmbedded
                ),
                remote_durability_unresolved: false,
                failure: None,
            },
            Err(error) => PersistenceCloseReport {
                ownership: self.ownership,
                scope_released: false,
                local_connection_released: false,
                engine_close_acknowledged: false,
                remote_durability_unresolved: matches!(
                    self.ownership,
                    PersistenceOwnership::OwnedRemote
                ),
                failure: Some(error.to_string()),
            },
        }
    }
}

async fn shutdown_failed_owned_client(db: &Surreal<Any>, error: anyhow::Error) -> anyhow::Error {
    match db.shutdown().await {
        Ok(()) => error,
        Err(cleanup_error) => error.context(format!(
            "SurrealDB initialization failed and owned client shutdown also failed: {cleanup_error}"
        )),
    }
}

/// Treat SurrealDB's "table does not exist" as an empty result set.
///
/// SurrealDB is schemaless: a table only comes into being when its first
/// record is written. Reads against a table that has never been written to
/// therefore fail rather than returning nothing, which would surface to API
/// clients as a 500 on any first-run or fresh-deploy instance. An absent
/// table and an empty table are indistinguishable to a caller listing
/// records, so both map to the empty case.
///
/// Errors that are not a missing table are returned unchanged.
///
/// # Errors
///
/// Returns the original error whenever its message does not identify a
/// missing table.
///
/// # Examples
///
/// ```ignore
/// let rows: Vec<Value> = empty_when_table_missing(response.take(0))?;
/// ```
pub(crate) fn empty_when_table_missing<T, E: std::fmt::Display>(
    result: std::result::Result<Vec<T>, E>,
) -> Result<Vec<T>> {
    result.or_else(|e| {
        if e.to_string().contains("does not exist") {
            Ok(Vec::new())
        } else {
            Err(anyhow::anyhow!(e.to_string()))
        }
    })
}

/// Treat SurrealDB's "table does not exist" as an absent record.
///
/// The single-record counterpart to [`empty_when_table_missing`]; see that
/// function for why a missing table is not an error on a read path.
///
/// # Errors
///
/// Returns the original error whenever its message does not identify a
/// missing table.
///
/// # Examples
///
/// ```ignore
/// let row: Option<Value> = none_when_table_missing(db.select(("t", id)).await)?;
/// ```
pub(crate) fn none_when_table_missing<T, E: std::fmt::Display>(
    result: std::result::Result<Option<T>, E>,
) -> Result<Option<T>> {
    result.or_else(|e| {
        if e.to_string().contains("does not exist") {
            Ok(None)
        } else {
            Err(anyhow::anyhow!(e.to_string()))
        }
    })
}

pub(crate) fn to_db_value<T: Serialize>(value: &T) -> Result<serde_json::Value> {
    serde_json::to_value(value).context("failed to serialize value for SurrealDB")
}

fn from_db_value<T: DeserializeOwned>(value: serde_json::Value) -> Result<T> {
    serde_json::from_value(value).context("failed to deserialize value from SurrealDB")
}

fn from_db_opt<T: DeserializeOwned>(value: Option<serde_json::Value>) -> Result<Option<T>> {
    value.map(from_db_value).transpose()
}

fn from_db_vec<T: DeserializeOwned>(values: Vec<serde_json::Value>) -> Result<Vec<T>> {
    values.into_iter().map(from_db_value).collect()
}

fn agent_thread_payload(record: &PersistedAgentThread) -> Result<serde_json::Value> {
    let thread = &record.thread;
    Ok(serde_json::json!({
        "owner_id": thread.owner_id,
        "thread_id": thread.thread_id,
        "root_thread_id": thread.root_thread_id,
        "root_run_id": thread.root_run_id,
        "parent_thread_id": thread.parent_thread_id,
        "canonical_path": thread.canonical_path,
        "revision": record.revision,
        "spawn_fence": 0,
        "data": serde_json::to_string(record)?,
    }))
}

/// Concurrent writes to one epoch may receive a confirmed rollback. Only a
/// single typed conflict plus its NotExecuted placeholders permits resubmission.
async fn epoch_write_errors<Q>(retry_conflict: bool, mut write: impl FnMut() -> Q)
    -> Result<std::collections::HashMap<usize, surrealdb::Error>, surrealdb::Error>
where
    Q: std::future::IntoFuture<Output = Result<surrealdb::IndexedResults, surrealdb::Error>>,
{
    use surrealdb::types::QueryError;
    let mut remaining = if retry_conflict { 2 } else { 0 };
    loop {
        let mut response = write().await?;
        let errors = response.take_errors();
        let mut causes = errors.values().filter(|error| error.query_details() != Some(&QueryError::NotExecuted));
        let rolled_back = matches!((causes.next(), causes.next()), (Some(error), None)
            if error.query_details() == Some(&QueryError::TransactionConflict));
        if !rolled_back || remaining == 0 { return Ok(errors); }
        remaining -= 1;
    }
}

fn check_agent_thread_write(mut response: surrealdb::IndexedResults) -> Result<()> {
    let errors = response.take_errors();
    // A transaction can mark earlier statements as cancelled. Inspect every
    // error so that cancellation wrappers do not obscure our deliberate refusal.
    for error in errors.values() {
        let message = error.to_string();
        if message.contains("uar_agent_thread_conflict") {
            return Err(AgentThreadStoreError::Conflict.into());
        }
        if message.contains("uar_agent_thread_exists") {
            return Err(AgentThreadStoreError::AlreadyExists.into());
        }
        if message.contains("uar_agent_thread_missing") {
            return Err(AgentThreadStoreError::NotFound.into());
        }
    }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) {
        return Err(error.into());
    }
    Ok(())
}

fn agent_instance_key(owner_id: &str, workspace_id: &str, instance_id: &str) -> String {
    crate::uar::persistence::tenant_storage_key(
        owner_id,
        &crate::uar::persistence::tenant_storage_key(workspace_id, instance_id),
    )
}

fn agent_instance_payload(record: &AgentInstanceRecord) -> Result<serde_json::Value> {
    Ok(serde_json::json!({
        "owner_id": record.owner_id,
        "workspace_id": record.workspace_id,
        "instance_id": record.instance_id,
        "schema_version": record.schema_version,
        "revision": record.revision as i64,
        "epoch": record.epoch as i64,
        "data": serde_json::to_string(record)?,
    }))
}

fn check_agent_instance_create(mut response: surrealdb::IndexedResults) -> Result<()> {
    let errors = response.take_errors();
    for error in errors.values() {
        if error.to_string().contains("uar_agent_instance_exists") {
            return Err(AgentInstanceStoreError::AlreadyExists.into());
        }
    }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) {
        return Err(error.into());
    }
    Ok(())
}

const OBSERVER_OUTBOX_RETAINED_EVENTS: u64 = 1024;

fn observer_subscription_key(owner_id: &str, workspace_id: &str, subscription_id: &str) -> String {
    agent_instance_key(owner_id, workspace_id, subscription_id)
}

fn observer_subscription_payload(record: &ObserverSubscription) -> Result<serde_json::Value> {
    Ok(serde_json::json!({
        "owner_id": record.owner_id,
        "workspace_id": record.workspace_id,
        "subscription_id": record.subscription_id,
        "revision": record.revision as i64,
        "data": serde_json::to_string(record)?,
    }))
}

fn occurrence_from_instance(
    record: &AgentInstanceRecord,
    event: &crate::uar::persistence::agent_instances::AgentInstanceEvent,
) -> Result<ObserverOccurrence> {
    let identity = serde_json::to_vec(&(
        &record.owner_id,
        &record.workspace_id,
        &record.instance_id,
        &record.session_id,
        event.sequence,
        &event.kind,
    ))?;
    let digest = Sha256::digest(identity);
    let occurrence_id = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(ObserverOccurrence {
        occurrence_id,
        owner_id: record.owner_id.clone(),
        workspace_id: record.workspace_id.clone(),
        source_instance_id: record.instance_id.clone(),
        conversation_id: record.session_id.clone(),
        sequence: event.sequence,
        kind: event.kind.clone(),
        command_id: event.command_id.clone(),
        attempt_id: event.attempt_id.clone(),
        root_run_id: event.root_run_id.clone(),
        epoch: event.epoch,
        committed_at: event.committed_at,
    })
}

fn occurrence_payload(occurrence: &ObserverOccurrence) -> Result<serde_json::Value> {
    Ok(serde_json::json!({
        "occurrence_id": occurrence.occurrence_id,
        "owner_id": occurrence.owner_id,
        "workspace_id": occurrence.workspace_id,
        "source_instance_id": occurrence.source_instance_id,
        "conversation_id": occurrence.conversation_id,
        "sequence": occurrence.sequence as i64,
        "data": serde_json::to_string(occurrence)?,
    }))
}

fn check_observer_write(mut response: surrealdb::IndexedResults) -> Result<bool> {
    let errors = response.take_errors();
    for error in errors.values() {
        let message = error.to_string();
        if message.contains("uar_observer_conflict") {
            return Ok(false);
        }
        if message.contains("uar_observer_exists") {
            return Err(ObserverStoreError::AlreadyExists.into());
        }
    }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) {
        return Err(error.into());
    }
    Ok(true)
}

fn canonical_receipt_payload(receipt: &CanonicalToolReceipt) -> Result<serde_json::Value> {
    Ok(serde_json::json!({
        "owner_id": receipt.owner_id,
        "run_id": receipt.run_id,
        "call_id": receipt.call_id,
        "sequence": receipt.sequence,
        "retained_bytes": receipt.retained_bytes,
        "data": serde_json::to_string(receipt)?,
    }))
}

fn canonical_receipt_write_needs_retry(mut response: surrealdb::IndexedResults) -> Result<bool> {
    let errors = response.take_errors();
    for error in errors.values() {
        let message = error.to_string();
        if message.contains("uar_canonical_receipt_conflict")
            || message.contains("uar_canonical_receipt_exists")
        {
            return Ok(true);
        }
    }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) {
        return Err(error.into());
    }
    Ok(false)
}

fn presentation_payload(record: &Presentation) -> Result<serde_json::Value> {
    Ok(serde_json::json!({
        "owner_id": record.owner_id, "presentation_id": record.id,
        "revision": record.revision, "data": serde_json::to_string(record)?
    }))
}

fn check_presentation_write(mut response: surrealdb::IndexedResults) -> Result<()> {
    let errors = response.take_errors();
    for error in errors.values() {
        if error.to_string().contains("uar_presentation_conflict") {
            return Err(PresentationStoreError::Conflict.into());
        }
    }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) {
        return Err(error.into());
    }
    Ok(())
}

/// The global policy uses a historical physical key shared by several dotted spellings.
fn settings_record_id(key: &str) -> Result<String> {
    let id = key.replace('.', "_");
    anyhow::ensure!(id != "run_policy_global" || key == "run_policy.global", "reserved global policy record");
    Ok(id)
}

fn tenant_record_payload<T: Serialize>(value: &T, logical_id: &str) -> Result<serde_json::Value> {
    let mut payload = to_db_value(value)?;
    let fields = payload
        .as_object_mut()
        .context("tenant-owned record must serialize as an object")?;
    fields.remove("id");
    fields.insert(
        "logical_id".to_string(),
        serde_json::Value::String(logical_id.to_string()),
    );
    Ok(payload)
}

fn restore_tenant_record_id(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(fields) = value.as_object_mut()
        && let Some(logical_id) = fields.remove("logical_id")
    {
        fields.insert("id".to_string(), logical_id);
    }
    value
}

fn restore_tenant_record_ids(values: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    values.into_iter().map(restore_tenant_record_id).collect()
}

impl SurrealDbProvider {
    /// On an explicit write, retire the anonymous predecessor in the same transaction.
    /// Admission reads can then safely be canceled without scheduling a migration.
    async fn write_conversation_policy_under_fence(
        &self, owner: &str, conversation: &str, record: Option<&crate::uar::domain::policy::ConversationPolicyRecord>,
    ) -> Result<()> {
        let payload = record.map(|value| tenant_record_payload(value, conversation)).transpose()?;
        self.db.query("BEGIN TRANSACTION;
            IF $saving {
                UPSERT type::record('conversation_policies', $key) CONTENT $payload;
            } ELSE {
                DELETE type::record('conversation_policies', $key);
            };
            DELETE conversation_policies WHERE id = type::record('conversation_policies', $conversation)
                AND conversation_id = $conversation AND (owner_id = $owner OR ($anonymous AND owner_id = NONE));
            COMMIT TRANSACTION;")
            .bind(("key", crate::uar::persistence::tenant_storage_key(owner, conversation)))
            .bind(("saving", record.is_some())).bind(("payload", payload))
            .bind(("owner", owner.to_owned())).bind(("conversation", conversation.to_owned()))
            .bind(("anonymous", owner == crate::session::ANONYMOUS_SESSION_OWNER)).await?.check()?;
        Ok(())
    }

    async fn fetch_tenant_record(
        &self,
        table: &str,
        owner_id: &str,
        logical_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let storage_key = crate::uar::persistence::tenant_storage_key(owner_id, logical_id);
        if let Some(record) = self.fetch_one(table, &storage_key).await? {
            return Ok(Some(restore_tenant_record_id(record)));
        }
        let legacy = self.fetch_one(table, logical_id).await?;
        Ok(legacy
            .filter(|record| {
                record.get("owner_id").and_then(serde_json::Value::as_str) == Some(owner_id)
            })
            .map(restore_tenant_record_id))
    }

    async fn fetch_all(&self, table: &str) -> Result<Vec<serde_json::Value>> {
        let mut resp = self.db.query(format!("SELECT * FROM {}", table)).await?;
        let rows: Vec<surrealdb::types::Value> = resp.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        rows.into_iter().map(surreal_to_json).collect()
    }

    async fn fetch_one(&self, table: &str, id: &str) -> Result<Option<serde_json::Value>> {
        let sql = format!("SELECT * FROM type::record('{}', $id)", table);
        let mut resp = self.db.query(sql).bind(("id", id.to_string())).await?;
        let rows: Vec<surrealdb::types::Value> = resp.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        rows.into_iter().next().map(surreal_to_json).transpose()
    }
}

#[async_trait]
impl PersistenceLayer for SurrealDbProvider {
    fn supports_durable_tool_receipts(&self) -> bool {
        self.durable_instances
    }
    fn supports_durable_client_tools(&self) -> bool {
        self.durable_instances
    }
    async fn create_client_tool_continuation(
        &self,
        row: &crate::uar::persistence::client_tools::ClientToolContinuation,
    ) -> Result<bool> {
        client_tools::create(self, row).await
    }
    async fn load_client_tool_continuation(
        &self,
        owner: &str,
        tenant: Option<&str>,
        agent: &str,
        batch: &str,
    ) -> Result<Option<crate::uar::persistence::client_tools::ClientToolContinuation>> {
        client_tools::load(self, owner, tenant, agent, batch).await
    }
    async fn load_client_tool_continuation_for_run(
        &self,
        owner: &str,
        tenant: Option<&str>,
        agent: &str,
        run: &str,
    ) -> Result<Option<crate::uar::persistence::client_tools::ClientToolContinuation>> {
        client_tools::load_for_run(self, owner, tenant, agent, run).await
    }
    async fn load_client_tool_continuation_for_session(
        &self,
        owner: &str,
        tenant: Option<&str>,
        session: &str,
        batch: &str,
    ) -> Result<Option<crate::uar::persistence::client_tools::ClientToolContinuation>> {
        client_tools::load_for_session(self, owner, tenant, session, batch).await
    }
    async fn compare_and_swap_client_tool_continuation(
        &self,
        before: &crate::uar::persistence::client_tools::ClientToolContinuation,
        after: &crate::uar::persistence::client_tools::ClientToolContinuation,
    ) -> Result<bool> {
        client_tools::transition(self, before, after).await
    }
    fn supports_durable_mcp_elicitations(&self) -> bool {
        self.durable_instances
    }
    async fn create_mcp_elicitation(
        &self,
        row: &crate::uar::persistence::mcp_elicitations::McpElicitationRecord,
    ) -> Result<()> {
        mcp_elicitations::create(self, row).await
    }
    async fn list_mcp_elicitations(
        &self,
        owner: &str,
        run: &str,
    ) -> Result<Vec<crate::uar::persistence::mcp_elicitations::McpElicitationRecord>> {
        mcp_elicitations::list(self, owner, run).await
    }
    async fn compare_and_swap_mcp_elicitation(
        &self,
        before: &crate::uar::persistence::mcp_elicitations::McpElicitationRecord,
        after: &crate::uar::persistence::mcp_elicitations::McpElicitationRecord,
    ) -> Result<bool> {
        mcp_elicitations::transition(self, before, after).await
    }
    fn supports_durable_a2ui_actions(&self) -> bool {
        self.durable_instances
    }
    async fn create_a2ui_action(
        &self,
        row: &crate::uar::persistence::a2ui_actions::A2uiActionReceipt,
    ) -> Result<bool> {
        a2ui_actions::create(self, row).await
    }
    async fn load_a2ui_action(
        &self,
        owner: &str,
        agent: &str,
        thread: &str,
        interaction: &str,
    ) -> Result<Option<crate::uar::persistence::a2ui_actions::A2uiActionReceipt>> {
        a2ui_actions::load(self, owner, agent, thread, interaction).await
    }
    fn supports_durable_agui_runs(&self) -> bool {
        self.durable_instances
    }
    async fn create_agui_run(
        &self,
        row: &crate::uar::persistence::agui_runs::AguiRunBinding,
        previous: Option<&crate::uar::persistence::agui_runs::AguiRunBinding>,
    ) -> Result<bool> {
        agui_runs::create(self, row, previous).await
    }
    async fn load_agui_run(
        &self,
        owner: &str,
        agent: &str,
        thread: &str,
        run: &str,
    ) -> Result<Option<crate::uar::persistence::agui_runs::AguiRunBinding>> {
        agui_runs::load(self, owner, agent, thread, run).await
    }
    async fn list_agui_runs(
        &self,
        owner: &str,
        agent: &str,
        thread: &str,
    ) -> Result<Vec<crate::uar::persistence::agui_runs::AguiRunBinding>> {
        agui_runs::list(self, owner, agent, thread).await
    }
    async fn compare_and_swap_agui_run(
        &self,
        before: &crate::uar::persistence::agui_runs::AguiRunBinding,
        after: &crate::uar::persistence::agui_runs::AguiRunBinding,
    ) -> Result<bool> {
        agui_runs::transition(self, before, after).await
    }
    fn supports_durable_run_history(&self) -> bool {
        self.durable_instances
    }
    async fn upsert_run_history_record(
        &self,
        record: &crate::uar::persistence::run_history::RunHistoryRecord,
    ) -> Result<()> {
        run_history::upsert_record(self, record).await
    }
    async fn list_conversation_run_history(
        &self,
        owner: &str,
        conversation: &str,
    ) -> Result<Vec<crate::uar::persistence::run_history::RunHistoryRecord>> {
        anyhow::ensure!(self.durable_instances, "durable_run_history_unsupported");
        // Legacy records lack conversation_id. Retain them as bounded candidates
        // rather than silently claiming they contain no later surface mutation.
        let mut response = self.db.query("SELECT VALUE data FROM durable_run_records WHERE owner_key=$owner AND (conversation_id=$conversation OR conversation_id=NONE) LIMIT 65")
            .bind(("owner",owner.to_owned())).bind(("conversation",conversation.to_owned())).await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        rows.iter()
            .map(|data| {
                let record: crate::uar::persistence::run_history::RunHistoryRecord =
                    serde_json::from_str(data)?;
                anyhow::ensure!(
                    record.owner_key.as_deref() == Some(owner),
                    "conversation_history_owner_conflict"
                );
                Ok(record)
            })
            .collect()
    }
    async fn load_run_history_record(
        &self,
        run_id: &str,
    ) -> Result<Option<crate::uar::persistence::run_history::RunHistoryRecord>> {
        run_history::load_record(self, run_id).await
    }
    async fn append_run_history_event(
        &self,
        event: &crate::uar::persistence::run_history::RunHistoryEvent,
    ) -> Result<()> {
        run_history::append_event(self, event).await
    }
    async fn load_run_history_events(
        &self,
        run_id: &str,
    ) -> Result<Vec<crate::uar::persistence::run_history::RunHistoryEvent>> {
        run_history::load_events(self, run_id).await
    }
    async fn bind_accounting_delegation(
        &self,
        link: &accounting::AccountingDelegation,
    ) -> Result<()> {
        accounting_records::bind_delegation(self, link).await
    }
    async fn get_accounting_delegation(
        &self,
        digest: &str,
    ) -> Result<Option<accounting::AccountingCall>> {
        accounting_records::delegation(self, digest).await
    }

    async fn reconcile_a2a_cancellation(
        &self,
        owner: &str,
        user: &str,
        history_owner: &str,
        agent: &str,
        task: &str,
    ) -> Result<Option<crate::uar::api::a2a::durable::A2aBinding>> {
        a2a_bindings::reconcile_cancellation(self, owner, user, history_owner, agent, task).await
    }
    fn supports_durable_a2a_bindings(&self) -> bool {
        self.durable_instances
    }
    async fn create_a2a_binding(
        &self,
        record: &crate::uar::api::a2a::durable::A2aBinding,
    ) -> Result<bool> {
        a2a_bindings::create(self, record).await
    }
    async fn load_a2a_binding(
        &self,
        owner: &str,
        agent: &str,
        task: &str,
    ) -> Result<Option<crate::uar::api::a2a::durable::A2aBinding>> {
        a2a_bindings::load(self, owner, agent, task).await
    }
    async fn load_a2a_context_binding(
        &self, owner: &str, agent: &str, context: &str,
    ) -> Result<Option<crate::uar::api::a2a::durable::A2aBinding>> {
        a2a_bindings::load_context(self, owner, agent, context).await
    }
    async fn compare_and_swap_a2a_binding(
        &self,
        before: &crate::uar::api::a2a::durable::A2aBinding,
        after: &crate::uar::api::a2a::durable::A2aBinding,
    ) -> Result<bool> {
        a2a_bindings::transition(self, before, after).await
    }
    async fn list_a2a_bindings(
        &self,
        owner: &str,
        agent: &str,
    ) -> Result<Vec<crate::uar::api::a2a::durable::A2aBinding>> {
        a2a_bindings::list(self, owner, agent).await
    }

    fn supports_durable_accounting(&self) -> bool {
        self.durable_instances
    }
    fn durable_store_eligibility(&self) -> DurableStoreEligibility {
        self.durable_store_eligibility
    }
    async fn admit_remote_grant(
        &self,
        owner: &str,
        accounting_id: &str,
        grant: &crate::uar::api::a2a::contract::UarUsageGrant,
        activity: accounting::RemoteGrantActivity,
    ) -> Result<accounting::RemoteGrantState> {
        accounting_remote_grants::admit(self, owner, accounting_id, grant, activity).await
    }
    async fn ensure_accounting_scope(
        &self,
        id: &accounting::ScopeIdentity,
        limits: &accounting::ScopeLimits,
    ) -> Result<accounting::AccountingScope> {
        accounting_records::ensure(self, id, limits).await
    }
    async fn get_accounting_scope(
        &self,
        id: &accounting::ScopeIdentity,
    ) -> Result<Option<accounting::AccountingScope>> {
        accounting_records::scope(self, id).await
    }
    async fn update_accounting_scope(
        &self,
        change: &accounting::ScopeUpdate,
    ) -> Result<accounting::AccountingScope> {
        accounting_records::update(self, change).await
    }
    async fn admit_accounting_call(
        &self,
        admission: &accounting::CallAdmission,
    ) -> Result<accounting::AccountingCall> {
        accounting_records::admit(self, admission).await
    }
    async fn record_accounting_usage(
        &self,
        usage: &accounting::CallUsage,
    ) -> Result<accounting::AccountingCall> {
        accounting_records::usage(self, usage).await
    }
    async fn list_accounting_calls(
        &self,
        owner: &str,
        run: &str,
    ) -> Result<Vec<accounting::AccountingCall>> {
        accounting_records::list(self, owner, run).await
    }

    fn supports_durable_ingestion(&self) -> bool {
        self.durable_instances
    }
    async fn accept_ingestion(
        &self,
        document: &KnowledgeDocument,
        source: &[u8],
    ) -> Result<IngestionJob> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&document.owner_id).await;
        ingestion_records::accept(self, document, source).await
    }
    async fn discover_ingestion(&self, limit: usize) -> Result<Vec<IngestionJob>> {
        ingestion_records::discover(self, limit).await
    }
    async fn ingestion_schedule(&self, limit: usize) -> Result<crate::uar::persistence::ingestion_records::IngestionSchedule> {
        ingestion_records::schedule(self, limit).await
    }
    async fn next_ingestion_due_at(&self) -> Result<Option<i64>> {
        ingestion_records::next_due_at(self).await
    }
    async fn get_ingestion_job(&self, owner: &str, document: &str) -> Result<Option<IngestionJob>> {
        ingestion_records::get(self, owner, document).await
    }
    async fn get_ingestion_source(&self, job: &IngestionJob) -> Result<Option<Vec<u8>>> {
        ingestion_records::source(self, job).await
    }
    async fn transition_ingestion(
        &self,
        before: &IngestionJob,
        after: &IngestionJob,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&before.owner_id).await;
        ingestion_records::transition(self, before, after).await
    }
    async fn publish_ingestion(
        &self,
        job: &IngestionJob,
        publication: &IngestionPublication,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&job.owner_id).await;
        ingestion_records::publish(self, job, publication).await
    }
    async fn reconcile_ingestion(&self) -> Result<()> {
        ingestion_records::reconcile(self).await
    }
    async fn begin_knowledge_regeneration(
        &self,
        owner: &str,
        kb: &str,
        target: &crate::uar::domain::knowledge::EmbeddingFingerprint,
    ) -> Result<crate::uar::domain::knowledge::KnowledgeRegeneration> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner).await;
        ingestion_records::begin_regeneration(self, owner, kb, target).await
    }
    async fn search_knowledge_scoped_in_space(
        &self,
        owner: &str,
        ids: &[&str],
        query: &[f32],
        limit: usize,
        min_score: f32,
        space: &crate::uar::domain::knowledge::EmbeddingFingerprint,
    ) -> Result<Vec<KnowledgeMatch>> {
        ingestion_records::search_in_space(
            self,
            owner,
            Some(ids),
            query,
            limit,
            min_score,
            Some(space),
        )
        .await
    }

    fn supports_durable_approvals(&self) -> bool {
        self.durable_instances
    }
    async fn create_approval_record(&self, record: &ApprovalRecord) -> Result<()> {
        approval_records::create(self, record).await
    }
    async fn transition_approval_record(
        &self,
        before: &ApprovalRecord,
        after: &ApprovalRecord,
    ) -> Result<bool> {
        approval_records::transition(self, before, after).await
    }
    async fn approval_issuer_excluded(&self, record: &ApprovalRecord) -> Result<bool> {
        approval_records::issuer_excluded(self, record).await
    }
    async fn list_approval_records(&self, owner: &str, run: &str) -> Result<Vec<ApprovalRecord>> {
        approval_records::list(self, owner, run).await
    }

    fn channel_observer_unavailable_reason(&self) -> &'static str {
        if self.remote_requires_durability_attestation {
            "remote_surreal_durability_not_attested"
        } else {
            "durable_channel_store_unavailable"
        }
    }

    fn supports_channel_observers(&self) -> bool {
        self.durable_instances
    }

    async fn create_channel_subscription(
        &self,
        record: &ChannelSubscription,
    ) -> Result<ChannelSubscription> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        let key = agent_instance_key(
            &record.owner_id,
            &record.workspace_id,
            &record.subscription_id,
        );
        self.db
            .query("CREATE type::record('channel_observer_subscriptions', $key) CONTENT $payload")
            .bind(("key", key))
            .bind((
                "payload",
                serde_json::json!({
                    "owner_id": record.owner_id,
                    "workspace_id": record.workspace_id,
                    "subscription_id": record.subscription_id,
                    "revision": record.revision as i64,
                    "data": serde_json::to_string(record)?,
                }),
            ))
            .await?
            .check()?;
        Ok(record.clone())
    }

    async fn load_channel_subscription(
        &self,
        owner: &str,
        workspace: &str,
        id: &str,
    ) -> Result<Option<ChannelSubscription>> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        let key = agent_instance_key(owner, workspace, id);
        let mut response = self
            .db
            .query("SELECT VALUE data FROM type::record('channel_observer_subscriptions', $key)")
            .bind(("key", key))
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        let record = rows
            .into_iter()
            .next()
            .map(|data| serde_json::from_str::<ChannelSubscription>(&data))
            .transpose()?;
        if record.as_ref().is_some_and(|value| {
            value.owner_id != owner
                || value.workspace_id != workspace
                || value.subscription_id != id
        }) {
            return Err(ChannelObserverStoreError::ScopeMismatch.into());
        }
        Ok(record)
    }

    async fn list_channel_subscriptions(
        &self,
        owner: &str,
        workspace: &str,
    ) -> Result<Vec<ChannelSubscription>> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        let mut response = self.db.query("SELECT VALUE data FROM channel_observer_subscriptions WHERE owner_id = $owner AND workspace_id = $workspace")
            .bind(("owner", owner.to_owned())).bind(("workspace", workspace.to_owned())).await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        let mut records = rows
            .into_iter()
            .map(|data| serde_json::from_str::<ChannelSubscription>(&data).map_err(Into::into))
            .collect::<Result<Vec<_>>>()?;
        if records
            .iter()
            .any(|value| value.owner_id != owner || value.workspace_id != workspace)
        {
            return Err(ChannelObserverStoreError::ScopeMismatch.into());
        }
        records.sort_by(|left, right| left.subscription_id.cmp(&right.subscription_id));
        Ok(records)
    }

    async fn compare_and_swap_channel_subscription(
        &self,
        before: &ChannelSubscription,
        after: &ChannelSubscription,
    ) -> Result<bool> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        if before.owner_id != after.owner_id
            || before.workspace_id != after.workspace_id
            || before.subscription_id != after.subscription_id
            || before.profile != after.profile
            || before.observer_instance_id != after.observer_instance_id
            || before.source != after.source
            || before.grant_issuer != after.grant_issuer
            || before.grant_id != after.grant_id
            || before.created_at != after.created_at
            || after.revision != before.revision + 1
        {
            return Err(ChannelObserverStoreError::ScopeMismatch.into());
        }
        let key = agent_instance_key(
            &before.owner_id,
            &before.workspace_id,
            &before.subscription_id,
        );
        let mut response = self.db.query("UPDATE type::record('channel_observer_subscriptions', $key) CONTENT $payload WHERE owner_id = $owner AND workspace_id = $workspace AND revision = $revision AND data = $old_data RETURN AFTER")
            .bind(("key", key)).bind(("owner", before.owner_id.clone())).bind(("workspace", before.workspace_id.clone()))
            .bind(("revision", before.revision as i64)).bind(("old_data", serde_json::to_string(before)?))
            .bind(("payload", serde_json::json!({"owner_id": after.owner_id, "workspace_id": after.workspace_id, "subscription_id": after.subscription_id, "revision": after.revision as i64, "data": serde_json::to_string(after)?})))
            .await?.check()?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        Ok(rows.len() == 1)
    }

    async fn create_channel_inbox_entry(
        &self,
        record: &ChannelInboxEntry,
    ) -> Result<ChannelInboxEntry> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        let key = agent_instance_key(
            &record.owner_id,
            &record.workspace_id,
            &format!("{}:{}", record.subscription_id, record.delivery_id),
        );
        let response = self.db.query("BEGIN TRANSACTION; LET $old = (SELECT * FROM type::record('channel_observer_inbox', $key))[0]; IF $old != NONE { THROW 'uar_channel_delivery_exists'; }; CREATE type::record('channel_observer_inbox', $key) CONTENT $payload; COMMIT TRANSACTION;")
            .bind(("key", key))
            .bind(("payload", serde_json::json!({"owner_id": record.owner_id, "workspace_id": record.workspace_id, "subscription_id": record.subscription_id, "delivery_id": record.delivery_id, "data": serde_json::to_string(record)?})))
            .await?;
        let mut response = response;
        let errors = response.take_errors();
        if errors
            .values()
            .any(|error| error.to_string().contains("uar_channel_delivery_exists"))
        {
            let existing = self
                .load_channel_inbox_entry(
                    &record.owner_id,
                    &record.workspace_id,
                    &record.subscription_id,
                    &record.delivery_id,
                )
                .await?;
            return existing.ok_or_else(|| ChannelObserverStoreError::Conflict.into());
        }
        if let Some((_, error)) = errors.into_iter().next() {
            return Err(error.into());
        }
        Ok(record.clone())
    }

    async fn load_channel_inbox_entry(
        &self,
        owner: &str,
        workspace: &str,
        subscription: &str,
        delivery: &str,
    ) -> Result<Option<ChannelInboxEntry>> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        let key = agent_instance_key(owner, workspace, &format!("{subscription}:{delivery}"));
        let mut response = self
            .db
            .query("SELECT VALUE data FROM type::record('channel_observer_inbox', $key)")
            .bind(("key", key))
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        let record = rows
            .into_iter()
            .next()
            .map(|data| serde_json::from_str::<ChannelInboxEntry>(&data))
            .transpose()?;
        if record.as_ref().is_some_and(|value| {
            value.owner_id != owner
                || value.workspace_id != workspace
                || value.subscription_id != subscription
                || value.delivery_id != delivery
        }) {
            return Err(ChannelObserverStoreError::ScopeMismatch.into());
        }
        Ok(record)
    }

    async fn list_channel_inbox_entries(
        &self,
        owner: &str,
        workspace: &str,
        subscription: &str,
    ) -> Result<Vec<ChannelInboxEntry>> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        let mut response = self.db.query("SELECT VALUE data FROM channel_observer_inbox WHERE owner_id = $owner AND workspace_id = $workspace AND subscription_id = $subscription")
            .bind(("owner", owner.to_owned())).bind(("workspace", workspace.to_owned()))
            .bind(("subscription", subscription.to_owned())).await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        let mut records = rows
            .into_iter()
            .map(|data| serde_json::from_str::<ChannelInboxEntry>(&data).map_err(Into::into))
            .collect::<Result<Vec<_>>>()?;
        if records.iter().any(|record| {
            record.owner_id != owner
                || record.workspace_id != workspace
                || record.subscription_id != subscription
        }) {
            return Err(ChannelObserverStoreError::ScopeMismatch.into());
        }
        records.sort_by(|left, right| {
            left.admitted_at
                .cmp(&right.admitted_at)
                .then_with(|| left.delivery_id.cmp(&right.delivery_id))
        });
        Ok(records)
    }

    async fn compare_and_swap_channel_inbox_entry(
        &self,
        before: &ChannelInboxEntry,
        after: &ChannelInboxEntry,
    ) -> Result<bool> {
        if !self.durable_instances {
            return Err(ChannelObserverStoreError::Unsupported.into());
        }
        if before.owner_id != after.owner_id
            || before.workspace_id != after.workspace_id
            || before.subscription_id != after.subscription_id
            || before.delivery_id != after.delivery_id
            || before.occurrence_id != after.occurrence_id
            || before.native_message_id != after.native_message_id
            || before.source_tenant_id != after.source_tenant_id
            || before.subscriber_cursor_id != after.subscriber_cursor_id
            || before.route_id != after.route_id
            || before.route_revision != after.route_revision
            || before.binding_revision != after.binding_revision
            || before.policy_revision != after.policy_revision
            || before.original_actor != after.original_actor
            || before.original_principal != after.original_principal
            || before.payload_sha256 != after.payload_sha256
            || before.admitted_at != after.admitted_at
            || before.classification != after.classification
            || (before.text_projection.is_some() && before.text_projection != after.text_projection)
            || (after.classification == ChannelProjectionClass::MetadataOnly
                && after.text_projection.is_some())
            || after.text_projection.as_ref().is_some_and(|text| {
                Sha256::digest(text.as_bytes())
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
                    != after.payload_sha256
            })
        {
            return Err(ChannelObserverStoreError::ScopeMismatch.into());
        }
        let key = agent_instance_key(
            &before.owner_id,
            &before.workspace_id,
            &format!("{}:{}", before.subscription_id, before.delivery_id),
        );
        let mut response = self.db.query("UPDATE type::record('channel_observer_inbox', $key) CONTENT $payload WHERE owner_id = $owner AND workspace_id = $workspace AND data = $old_data RETURN AFTER")
            .bind(("key", key)).bind(("owner", before.owner_id.clone())).bind(("workspace", before.workspace_id.clone()))
            .bind(("old_data", serde_json::to_string(before)?))
            .bind(("payload", serde_json::json!({"owner_id": after.owner_id, "workspace_id": after.workspace_id, "subscription_id": after.subscription_id, "delivery_id": after.delivery_id, "data": serde_json::to_string(after)?})))
            .await?.check()?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        Ok(rows.len() == 1)
    }

    fn supports_durable_observers(&self) -> bool {
        self.durable_instances
    }

    async fn create_observer_subscription(
        &self,
        subscription: &ObserverSubscription,
    ) -> Result<ObserverSubscription> {
        if !self.durable_instances {
            return Err(ObserverStoreError::Unsupported.into());
        }
        subscription.validate(&subscription.owner_id, &subscription.workspace_id)?;
        if subscription.revision != 0
            || !subscription.inbox.is_empty()
            || !subscription.gaps.is_empty()
            || !subscription.cursors.is_empty()
            || subscription.revoked
        {
            return Err(ObserverStoreError::InvalidRecord.into());
        }
        let key = observer_subscription_key(
            &subscription.owner_id,
            &subscription.workspace_id,
            &subscription.subscription_id,
        );
        let response = self
            .db
            .query(
                "BEGIN TRANSACTION;
             LET $old = (SELECT * FROM type::record('observer_subscriptions', $key))[0];
             IF $old != NONE { THROW 'uar_observer_exists'; };
             CREATE type::record('observer_subscriptions', $key) CONTENT $payload;
             COMMIT TRANSACTION;",
            )
            .bind(("key", key))
            .bind(("payload", observer_subscription_payload(subscription)?))
            .await?;
        check_observer_write(response)?;
        Ok(subscription.clone())
    }

    async fn load_observer_subscription(
        &self,
        owner_id: &str,
        workspace_id: &str,
        subscription_id: &str,
    ) -> Result<Option<ObserverSubscription>> {
        if !self.durable_instances {
            return Err(ObserverStoreError::Unsupported.into());
        }
        let key = observer_subscription_key(owner_id, workspace_id, subscription_id);
        let mut response = self
            .db
            .query("SELECT VALUE data FROM type::record('observer_subscriptions', $key)")
            .bind(("key", key))
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        if rows.len() > 1 {
            return Err(ObserverStoreError::InvalidRecord.into());
        }
        rows.into_iter()
            .next()
            .map(|data| {
                let record: ObserverSubscription = serde_json::from_str(&data)?;
                record.validate(owner_id, workspace_id)?;
                if record.subscription_id != subscription_id {
                    return Err(ObserverStoreError::InvalidRecord.into());
                }
                Ok(record)
            })
            .transpose()
    }

    async fn list_observer_subscriptions(
        &self,
        owner_id: &str,
        workspace_id: &str,
    ) -> Result<Vec<ObserverSubscription>> {
        if !self.durable_instances {
            return Err(ObserverStoreError::Unsupported.into());
        }
        let mut response = self.db.query(
            "SELECT VALUE data FROM observer_subscriptions WHERE owner_id = $owner AND workspace_id = $workspace",
        ).bind(("owner", owner_id.to_string()))
        .bind(("workspace", workspace_id.to_string()))
        .await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        let mut records = rows
            .into_iter()
            .map(|data| {
                let record: ObserverSubscription = serde_json::from_str(&data)?;
                record.validate(owner_id, workspace_id)?;
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        records.sort_by(|left, right| left.subscription_id.cmp(&right.subscription_id));
        Ok(records)
    }

    async fn list_all_observer_subscriptions(&self) -> Result<Vec<ObserverSubscription>> {
        if !self.durable_instances {
            return Err(ObserverStoreError::Unsupported.into());
        }
        let mut response = self
            .db
            .query("SELECT VALUE data FROM observer_subscriptions")
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        let mut records = rows
            .into_iter()
            .map(|data| {
                let record: ObserverSubscription = serde_json::from_str(&data)?;
                record.validate(&record.owner_id, &record.workspace_id)?;
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        records.sort_by(|left, right| {
            (&left.owner_id, &left.workspace_id, &left.subscription_id).cmp(&(
                &right.owner_id,
                &right.workspace_id,
                &right.subscription_id,
            ))
        });
        Ok(records)
    }

    async fn compare_and_swap_observer_subscription(
        &self,
        owner_id: &str,
        workspace_id: &str,
        expected_revision: u64,
        next: &ObserverSubscription,
    ) -> Result<bool> {
        if !self.durable_instances {
            return Err(ObserverStoreError::Unsupported.into());
        }
        if next.owner_id != owner_id || next.workspace_id != workspace_id {
            return Err(ObserverStoreError::ScopeMismatch.into());
        }
        let current = self
            .load_observer_subscription(owner_id, workspace_id, &next.subscription_id)
            .await?
            .ok_or(ObserverStoreError::NotFound)?;
        if current.revision != expected_revision {
            return Ok(false);
        }
        current.validate_next(next)?;
        let key = observer_subscription_key(owner_id, workspace_id, &next.subscription_id);
        let mut response = self
            .db
            .query(
                "UPDATE type::record('observer_subscriptions', $key) CONTENT $payload
             WHERE owner_id = $owner AND workspace_id = $workspace
               AND revision = $revision AND data = $old_data RETURN AFTER",
            )
            .bind(("key", key))
            .bind(("owner", owner_id.to_string()))
            .bind(("workspace", workspace_id.to_string()))
            .bind(("revision", expected_revision as i64))
            .bind(("old_data", serde_json::to_string(&current)?))
            .bind(("payload", observer_subscription_payload(next)?))
            .await?
            .check()?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        Ok(rows.len() == 1)
    }

    async fn list_instance_occurrences(
        &self,
        owner_id: &str,
        workspace_id: &str,
        source_instance_id: &str,
        after_sequence: Option<u64>,
        limit: usize,
    ) -> Result<Vec<ObserverOccurrence>> {
        if !self.durable_instances {
            return Err(ObserverStoreError::Unsupported.into());
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let query = if after_sequence.is_some() {
            "SELECT VALUE data FROM agent_instance_occurrences
             WHERE owner_id = $owner AND workspace_id = $workspace
               AND source_instance_id = $source AND sequence > $after
             ORDER BY sequence ASC LIMIT $limit"
        } else {
            "SELECT VALUE data FROM agent_instance_occurrences
             WHERE owner_id = $owner AND workspace_id = $workspace
               AND source_instance_id = $source
             ORDER BY sequence ASC LIMIT $limit"
        };
        let mut response = self
            .db
            .query(query)
            .bind(("owner", owner_id.to_string()))
            .bind(("workspace", workspace_id.to_string()))
            .bind(("source", source_instance_id.to_string()))
            .bind(("after", after_sequence.unwrap_or(0) as i64))
            .bind((
                "limit",
                limit.min(OBSERVER_OUTBOX_RETAINED_EVENTS as usize) as i64,
            ))
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        rows.into_iter()
            .map(|data| {
                let occurrence: ObserverOccurrence = serde_json::from_str(&data)?;
                if occurrence.owner_id != owner_id
                    || occurrence.workspace_id != workspace_id
                    || occurrence.source_instance_id != source_instance_id
                {
                    return Err(ObserverStoreError::ScopeMismatch.into());
                }
                Ok(occurrence)
            })
            .collect()
    }

    async fn instance_occurrence_bounds(
        &self,
        owner_id: &str,
        workspace_id: &str,
        source_instance_id: &str,
    ) -> Result<ObserverOccurrenceBounds> {
        if !self.durable_instances {
            return Err(ObserverStoreError::Unsupported.into());
        }
        let mut response = self
            .db
            .query(
                "SELECT VALUE sequence FROM agent_instance_occurrences
             WHERE owner_id = $owner AND workspace_id = $workspace AND source_instance_id = $source
             ORDER BY sequence ASC LIMIT 1;
             SELECT VALUE sequence FROM agent_instance_occurrences
             WHERE owner_id = $owner AND workspace_id = $workspace AND source_instance_id = $source
             ORDER BY sequence DESC LIMIT 1;",
            )
            .bind(("owner", owner_id.to_string()))
            .bind(("workspace", workspace_id.to_string()))
            .bind(("source", source_instance_id.to_string()))
            .await?
            .check()?;
        let low: Vec<i64> = response.take(0)?;
        let high: Vec<i64> = response.take(1)?;
        Ok(ObserverOccurrenceBounds {
            low: low.into_iter().next().map(|value| value as u64),
            high: high.into_iter().next().map(|value| value as u64),
        })
    }

    fn supports_durable_agent_instances(&self) -> bool {
        self.durable_instances
    }

    async fn create_agent_instance(
        &self,
        record: &AgentInstanceRecord,
    ) -> Result<AgentInstanceRecord> {
        if !self.durable_instances {
            return Err(AgentInstanceStoreError::Unsupported.into());
        }
        record.validate(&record.owner_id, &record.workspace_id)?;
        if record.revision != 0
            || record.epoch != 0
            || record.active_attempt.is_some()
            || !record.inbox.is_empty()
            || !record.events.is_empty()
            || record.next_event_sequence != 0
        {
            return Err(AgentInstanceStoreError::InvalidRecord.into());
        }
        let key = agent_instance_key(&record.owner_id, &record.workspace_id, &record.instance_id);
        let response = self
            .db
            .query(
                "BEGIN TRANSACTION;
             LET $old = (SELECT * FROM type::record('agent_instances', $key))[0];
             IF $old != NONE { THROW 'uar_agent_instance_exists'; };
             CREATE type::record('agent_instances', $key) CONTENT $payload;
             COMMIT TRANSACTION;",
            )
            .bind(("key", key))
            .bind(("payload", agent_instance_payload(record)?))
            .await?;
        check_agent_instance_create(response)?;
        Ok(record.clone())
    }

    async fn load_agent_instance(
        &self,
        owner_id: &str,
        workspace_id: &str,
        instance_id: &str,
    ) -> Result<Option<AgentInstanceRecord>> {
        if !self.durable_instances {
            return Err(AgentInstanceStoreError::Unsupported.into());
        }
        let key = agent_instance_key(owner_id, workspace_id, instance_id);
        let mut response = self
            .db
            .query("SELECT VALUE data FROM type::record('agent_instances', $key)")
            .bind(("key", key))
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        if rows.len() > 1 {
            return Err(AgentInstanceStoreError::InvalidRecord.into());
        }
        rows.into_iter()
            .next()
            .map(|data| {
                let record: AgentInstanceRecord = serde_json::from_str(&data)?;
                record.validate(owner_id, workspace_id)?;
                if record.instance_id != instance_id {
                    return Err(AgentInstanceStoreError::InvalidRecord.into());
                }
                Ok(record)
            })
            .transpose()
    }

    async fn list_agent_instances(
        &self,
        owner_id: &str,
        workspace_id: &str,
    ) -> Result<Vec<AgentInstanceRecord>> {
        if !self.durable_instances {
            return Err(AgentInstanceStoreError::Unsupported.into());
        }
        let mut response = self.db.query(
            "SELECT VALUE data FROM agent_instances WHERE owner_id = $owner AND workspace_id = $workspace",
        )
        .bind(("owner", owner_id.to_string()))
        .bind(("workspace", workspace_id.to_string()))
        .await?
        .check()?;
        let rows: Vec<String> = response.take(0)?;
        let mut records = rows
            .into_iter()
            .map(|data| {
                let record: AgentInstanceRecord = serde_json::from_str(&data)?;
                record.validate(owner_id, workspace_id)?;
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        records.sort_by(|left, right| left.instance_id.cmp(&right.instance_id));
        Ok(records)
    }

    async fn compare_and_swap_agent_instance(
        &self,
        owner_id: &str,
        workspace_id: &str,
        expected_revision: u64,
        expected_epoch: u64,
        next: &AgentInstanceRecord,
    ) -> Result<bool> {
        if !self.durable_instances {
            return Err(AgentInstanceStoreError::Unsupported.into());
        }
        if next.owner_id != owner_id || next.workspace_id != workspace_id {
            return Err(AgentInstanceStoreError::ScopeMismatch.into());
        }
        let current = self
            .load_agent_instance(owner_id, workspace_id, &next.instance_id)
            .await?
            .ok_or(AgentInstanceStoreError::NotFound)?;
        if current.revision != expected_revision || current.epoch != expected_epoch {
            return Ok(false);
        }
        current.validate_next(next)?;
        let occurrences = next
            .newly_appended_events
            .iter()
            .map(|event| {
                occurrence_from_instance(next, event)
                    .and_then(|occurrence| occurrence_payload(&occurrence))
            })
            .collect::<Result<Vec<_>>>()?;

        // Retention is part of this source transaction. If a lagging subscription
        // loses an occurrence, its exact gap is recorded before any row is removed.
        let retention_cutoff = next
            .next_event_sequence
            .checked_sub(OBSERVER_OUTBOX_RETAINED_EVENTS + 1);
        let mut subscription_updates = Vec::new();
        if let Some(cutoff) = retention_cutoff {
            for current_subscription in self
                .list_observer_subscriptions(owner_id, workspace_id)
                .await?
            {
                if current_subscription.revoked
                    || !current_subscription
                        .source_instance_ids
                        .contains(&next.instance_id)
                {
                    continue;
                }
                let cursor_start = current_subscription
                    .cursors
                    .get(&next.instance_id)
                    .and_then(|sequence| sequence.checked_add(1))
                    .unwrap_or(0);
                let prior_gap_end = current_subscription
                    .gaps
                    .iter()
                    .filter(|gap| gap.source_instance_id == next.instance_id)
                    .map(|gap| gap.missing_through)
                    .max();
                let missing_from = prior_gap_end
                    .and_then(|sequence| sequence.checked_add(1))
                    .map_or(cursor_start, |after_gap| after_gap.max(cursor_start));
                if missing_from > cutoff {
                    continue;
                }
                let mut subscription = current_subscription.clone();
                if let Some(gap) = subscription.gaps.iter_mut().find(|gap| {
                    gap.source_instance_id == next.instance_id
                        && gap.acknowledged_at.is_none()
                        && gap.missing_through.checked_add(1) == Some(missing_from)
                }) {
                    gap.missing_through = cutoff;
                } else {
                    if subscription.gaps.len()
                        >= crate::uar::persistence::observers::MAX_OBSERVER_GAPS
                    {
                        if let Some(index) = subscription
                            .gaps
                            .iter()
                            .position(|gap| gap.acknowledged_at.is_some())
                        {
                            subscription.gaps.remove(index);
                        }
                    }
                    subscription
                        .gaps
                        .push(crate::uar::persistence::observers::ObserverGap {
                            source_instance_id: next.instance_id.clone(),
                            missing_from,
                            missing_through: cutoff,
                            detected_at: chrono::Utc::now(),
                            acknowledged_at: None,
                        });
                }
                subscription.revision = subscription
                    .revision
                    .checked_add(1)
                    .ok_or(ObserverStoreError::RevisionExhausted)?;
                subscription.updated_at = chrono::Utc::now().max(subscription.updated_at);
                current_subscription.validate_next(&subscription)?;
                subscription_updates.push(serde_json::json!({
                    "key": observer_subscription_key(owner_id, workspace_id, &subscription.subscription_id),
                    "old_data": serde_json::to_string(&current_subscription)?,
                    "revision": current_subscription.revision as i64,
                    "payload": observer_subscription_payload(&subscription)?,
                }));
            }
        }
        let key = agent_instance_key(owner_id, workspace_id, &next.instance_id);
        let mut response = self
            .db
            .query(
                "BEGIN TRANSACTION;
                 LET $updated = UPDATE type::record('agent_instances', $key) CONTENT $payload
                     WHERE owner_id = $owner AND workspace_id = $workspace
                       AND revision = $revision AND epoch = $epoch AND data = $old_data
                     RETURN AFTER;
                 IF array::len($updated) != 1 {
                     THROW 'uar_agent_instance_conflict';
                 };
                 FOR $occurrence IN $occurrences {
                     CREATE type::record('agent_instance_occurrences', $occurrence.occurrence_id)
                         CONTENT $occurrence;
                 };
                 FOR $subscription IN $subscription_updates {
                     LET $updated_subscription = UPDATE type::record('observer_subscriptions', $subscription.key)
                         CONTENT $subscription.payload
                         WHERE revision = $subscription.revision AND data = $subscription.old_data
                         RETURN AFTER;
                     IF array::len($updated_subscription) != 1 {
                         THROW 'uar_observer_conflict';
                     };
                 };
                 IF $prune {
                     DELETE agent_instance_occurrences WHERE owner_id = $owner
                         AND workspace_id = $workspace AND source_instance_id = $source
                         AND sequence <= $cutoff;
                 };
                 COMMIT TRANSACTION;",
            )
            .bind(("key", key))
            .bind(("owner", owner_id.to_string()))
            .bind(("workspace", workspace_id.to_string()))
            .bind(("source", next.instance_id.clone()))
            .bind(("revision", expected_revision as i64))
            .bind(("epoch", expected_epoch as i64))
            .bind(("old_data", serde_json::to_string(&current)?))
            .bind(("payload", agent_instance_payload(next)?))
            .bind(("occurrences", occurrences))
            .bind(("subscription_updates", subscription_updates))
            .bind(("prune", retention_cutoff.is_some()))
            .bind(("cutoff", retention_cutoff.unwrap_or(0) as i64))
            .await?;
        let errors = response.take_errors();
        for error in errors.values() {
            let message = error.to_string();
            if message.contains("uar_agent_instance_conflict")
                || message.contains("uar_observer_conflict")
            {
                return Ok(false);
            }
        }
        if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) {
            return Err(error.into());
        }
        Ok(true)
    }

    async fn create_presentation(
        &self,
        owner_id: &str,
        draft: &PresentationDraft,
    ) -> Result<Presentation> {
        let record = presentations::new_record(owner_id, draft)?;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &record.id);
        self.db
            .query("CREATE type::record('presentations', $key) CONTENT $payload")
            .bind(("key", key))
            .bind(("payload", presentation_payload(&record)?))
            .await?
            .check()?;
        Ok(record)
    }

    async fn get_presentation(&self, owner_id: &str, id: &str) -> Result<Option<Presentation>> {
        let mut response = self.db.query("SELECT VALUE data FROM presentations WHERE owner_id = $owner AND presentation_id = $id")
            .bind(("owner", owner_id.to_string())).bind(("id", id.to_string())).await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        rows.into_iter()
            .next()
            .map(|data| Ok(serde_json::from_str(&data)?))
            .transpose()
    }

    async fn list_presentations(&self, owner_id: &str) -> Result<Vec<Presentation>> {
        let mut response = self
            .db
            .query("SELECT * FROM presentations WHERE owner_id = $owner ORDER BY presentation_id")
            .bind(("owner", owner_id.to_string()))
            .await?
            .check()?;
        let rows: Vec<serde_json::Value> = response.take(0)?;
        rows.into_iter()
            .map(|row| {
                let data = row["data"]
                    .as_str()
                    .context("Presentation envelope has no data")?;
                Ok(serde_json::from_str(data)?)
            })
            .collect()
    }

    async fn update_presentation(
        &self,
        owner_id: &str,
        id: &str,
        expected_revision: u64,
        draft: &PresentationDraft,
    ) -> Result<Presentation> {
        let current = self
            .get_presentation(owner_id, id)
            .await?
            .ok_or(PresentationStoreError::NotFound)?;
        let next = presentations::next_record(&current, expected_revision, draft)?;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        let response = self
            .db
            .query(
                "BEGIN TRANSACTION;
             LET $old = (SELECT * FROM type::record('presentations', $key))[0];
             IF $old = NONE OR $old.revision != $expected { THROW 'uar_presentation_conflict'; };
             UPDATE type::record('presentations', $key) CONTENT $payload;
             COMMIT TRANSACTION;",
            )
            .bind(("key", key))
            .bind(("expected", current.revision as i64))
            .bind(("payload", presentation_payload(&next)?))
            .await?;
        check_presentation_write(response)?;
        Ok(next)
    }

    async fn delete_presentation(
        &self,
        owner_id: &str,
        id: &str,
        expected_revision: u64,
    ) -> Result<()> {
        let current = self
            .get_presentation(owner_id, id)
            .await?
            .ok_or(PresentationStoreError::NotFound)?;
        if current.revision != expected_revision {
            return Err(PresentationStoreError::Conflict.into());
        }
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        let response = self
            .db
            .query(
                "BEGIN TRANSACTION;
             LET $old = (SELECT * FROM type::record('presentations', $key))[0];
             IF $old = NONE OR $old.revision != $expected { THROW 'uar_presentation_conflict'; };
             DELETE type::record('presentations', $key);
             COMMIT TRANSACTION;",
            )
            .bind(("key", key))
            .bind(("expected", current.revision as i64))
            .await?;
        check_presentation_write(response)
    }

    async fn create_agent_root(
        &self,
        owner_id: &str,
        thread: &AgentThread,
    ) -> Result<PersistedAgentThread> {
        let record = agent_threads::new_root(owner_id, thread)?;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &thread.thread_id);
        let response = self.db.query(
            "BEGIN TRANSACTION;
             LET $old = (SELECT * FROM type::record('agent_threads', $key))[0];
             LET $path = (SELECT VALUE thread_id FROM agent_threads
                 WHERE owner_id = $owner AND root_run_id = $root_run AND canonical_path = $path_name)[0];
             IF $old != NONE OR $path != NONE { THROW 'uar_agent_thread_exists'; };
             CREATE type::record('agent_threads', $key) CONTENT $payload;
             COMMIT TRANSACTION;",
        ).bind(("key", key)).bind(("owner", owner_id.to_string()))
            .bind(("root_run", thread.root_run_id.clone())).bind(("path_name", thread.canonical_path.clone()))
            .bind(("payload", agent_thread_payload(&record)?)).await?;
        check_agent_thread_write(response)?;
        Ok(record)
    }

    async fn create_agent_child(
        &self,
        owner_id: &str,
        thread: &AgentThread,
        edge: &AgentEdge,
    ) -> Result<PersistedAgentThread> {
        let parent_id = thread
            .parent_thread_id
            .as_deref()
            .ok_or(AgentThreadStoreError::InvalidTransition)?;
        let root = self
            .load_agent_thread(owner_id, &thread.root_thread_id)
            .await?
            .ok_or(AgentThreadStoreError::NotFound)?;
        let parent = if parent_id == thread.root_thread_id {
            root.clone()
        } else {
            self.load_agent_thread(owner_id, parent_id)
                .await?
                .ok_or(AgentThreadStoreError::NotFound)?
        };
        let record = agent_threads::new_child(owner_id, thread, edge, &parent, &root)?;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &thread.thread_id);
        let parent_key = crate::uar::persistence::tenant_storage_key(owner_id, parent_id);
        let root_key =
            crate::uar::persistence::tenant_storage_key(owner_id, &thread.root_thread_id);
        let edge_payload = serde_json::json!({
            "owner_id": edge.owner_id, "child_thread_id": edge.child_thread_id,
            "parent_thread_id": edge.parent_thread_id, "root_thread_id": edge.root_thread_id,
            "root_run_id": edge.root_run_id, "canonical_path": edge.canonical_path,
            "data": serde_json::to_string(edge)?,
        });
        let response = self.db.query(
            "BEGIN TRANSACTION;
             LET $parent = (SELECT * FROM type::record('agent_threads', $parent_key))[0];
             LET $root = (SELECT * FROM type::record('agent_threads', $root_key))[0];
             IF $parent = NONE OR $root = NONE { THROW 'uar_agent_thread_missing'; };
             IF $parent.data != $parent_data OR $root.data != $root_data {
                 THROW 'uar_agent_thread_conflict';
             };
             LET $old = (SELECT * FROM type::record('agent_threads', $key))[0];
             LET $old_edge = (SELECT * FROM type::record('agent_edges', $key))[0];
             LET $path = (SELECT VALUE thread_id FROM agent_threads
                 WHERE owner_id = $owner AND root_run_id = $root_run AND canonical_path = $path_name)[0];
             IF $old != NONE OR $old_edge != NONE OR $path != NONE { THROW 'uar_agent_thread_exists'; };
             -- Write decision records too: a concurrent parent/root state
             -- change must conflict, not commit a spawn from an obsolete read.
             UPDATE type::record('agent_threads', $root_key) SET spawn_fence += 1;
             IF $parent_key != $root_key {
                 UPDATE type::record('agent_threads', $parent_key) SET spawn_fence += 1;
             };
             CREATE type::record('agent_threads', $key) CONTENT $payload;
             CREATE type::record('agent_edges', $key) CONTENT $edge_payload;
             COMMIT TRANSACTION;",
        ).bind(("key", key)).bind(("parent_key", parent_key)).bind(("root_key", root_key))
            .bind(("parent_data", serde_json::to_string(&parent)?)).bind(("root_data", serde_json::to_string(&root)?))
            .bind(("owner", owner_id.to_string())).bind(("root_run", thread.root_run_id.clone()))
            .bind(("path_name", thread.canonical_path.clone())).bind(("payload", agent_thread_payload(&record)?))
            .bind(("edge_payload", edge_payload)).await?;
        check_agent_thread_write(response)?;
        Ok(record)
    }

    async fn load_agent_thread(
        &self,
        owner_id: &str,
        thread_id: &str,
    ) -> Result<Option<PersistedAgentThread>> {
        let mut response = self.db.query(
            "SELECT VALUE data FROM agent_threads WHERE owner_id = $owner AND thread_id = $thread",
        ).bind(("owner", owner_id.to_string())).bind(("thread", thread_id.to_string())).await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        if rows.len() > 1 {
            return Err(AgentThreadStoreError::AlreadyExists.into());
        }
        rows.into_iter()
            .next()
            .map(|data| {
                let record: PersistedAgentThread = serde_json::from_str(&data)?;
                agent_threads::validate_lookup(&record, owner_id, thread_id)?;
                Ok(record)
            })
            .transpose()
    }

    async fn update_agent_thread(
        &self,
        owner_id: &str,
        expected_revision: u64,
        thread: &AgentThread,
    ) -> Result<PersistedAgentThread> {
        let current = self
            .load_agent_thread(owner_id, &thread.thread_id)
            .await?
            .ok_or(AgentThreadStoreError::NotFound)?;
        let next = agent_threads::next_record(owner_id, &current, expected_revision, thread)?;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &thread.thread_id);
        let response = self.db.query(
            "BEGIN TRANSACTION;
             LET $old = (SELECT * FROM type::record('agent_threads', $key))[0];
             IF $old = NONE { THROW 'uar_agent_thread_missing'; };
             IF $old.revision != $expected OR $old.data != $current_data { THROW 'uar_agent_thread_conflict'; };
             UPDATE type::record('agent_threads', $key) CONTENT $payload;
             COMMIT TRANSACTION;",
        ).bind(("key", key)).bind(("expected", expected_revision as i64))
            .bind(("current_data", serde_json::to_string(&current)?))
            .bind(("payload", agent_thread_payload(&next)?)).await?;
        check_agent_thread_write(response)?;
        Ok(next)
    }

    async fn list_agent_threads(
        &self,
        owner_id: &str,
        root_run_id: &str,
    ) -> Result<Vec<PersistedAgentThread>> {
        let mut response = self.db.query(
            "SELECT VALUE data FROM agent_threads WHERE owner_id = $owner AND root_run_id = $root_run",
        ).bind(("owner", owner_id.to_string())).bind(("root_run", root_run_id.to_string())).await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        let records = rows
            .into_iter()
            .map(|data| serde_json::from_str(&data))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(agent_threads::ordered_threads(
            records,
            owner_id,
            root_run_id,
        )?)
    }

    async fn list_agent_edges(&self, owner_id: &str, root_run_id: &str) -> Result<Vec<AgentEdge>> {
        let mut response = self.db.query(
            "SELECT VALUE data FROM agent_edges WHERE owner_id = $owner AND root_run_id = $root_run",
        ).bind(("owner", owner_id.to_string())).bind(("root_run", root_run_id.to_string())).await?.check()?;
        let rows: Vec<String> = response.take(0)?;
        let edges = rows
            .into_iter()
            .map(|data| serde_json::from_str(&data))
            .collect::<Result<Vec<_>, _>>()?;
        let threads = self.list_agent_threads(owner_id, root_run_id).await?;
        Ok(agent_threads::ordered_edges(
            edges,
            &threads,
            owner_id,
            root_run_id,
        )?)
    }

    async fn save_canonical_tool_receipt(
        &self,
        receipt: &CanonicalToolReceipt,
    ) -> Result<CanonicalToolReceipt> {
        receipt.validate()?;
        let run_key =
            crate::uar::persistence::tenant_storage_key(&receipt.owner_id, &receipt.run_id);
        let receipt_id =
            crate::uar::persistence::tenant_storage_key(&receipt.run_id, &receipt.call_id);
        let receipt_key =
            crate::uar::persistence::tenant_storage_key(&receipt.owner_id, &receipt_id);
        for _ in 0..16 {
            let existing = self
                .list_canonical_tool_receipts(&receipt.owner_id, &receipt.run_id)
                .await?;
            if let Some(stored) = existing
                .iter()
                .find(|stored| stored.call_id == receipt.call_id)
            {
                return Ok(agent_threads::reconcile_canonical_receipt(stored, receipt)?);
            }
            let retained_before = existing.iter().try_fold(0_u64, |total, stored| {
                total
                    .checked_add(stored.retained_bytes)
                    .ok_or(CanonicalReceiptStoreError::InvalidRecord)
            })?;
            let stored = receipt.clone().admit_to_run(retained_before)?;
            let retained_after = retained_before
                .checked_add(stored.retained_bytes)
                .ok_or(CanonicalReceiptStoreError::InvalidRecord)?;
            let response = self
                .db
                .query(
                    "BEGIN TRANSACTION;
                     LET $run = (SELECT * FROM type::record('canonical_tool_receipt_runs', $run_key))[0];
                     IF $run = NONE AND $retained_before != 0 { THROW 'uar_canonical_receipt_conflict'; };
                     IF $run != NONE AND $run.retained_bytes != $retained_before { THROW 'uar_canonical_receipt_conflict'; };
                     LET $old = (SELECT * FROM type::record('canonical_tool_receipts', $receipt_key))[0];
                     IF $old != NONE { THROW 'uar_canonical_receipt_exists'; };
                     IF $run = NONE {
                         CREATE type::record('canonical_tool_receipt_runs', $run_key) CONTENT $run_payload;
                     } ELSE {
                         UPDATE type::record('canonical_tool_receipt_runs', $run_key) SET retained_bytes = $retained_after;
                     };
                     CREATE type::record('canonical_tool_receipts', $receipt_key) CONTENT $receipt_payload;
                     COMMIT TRANSACTION;",
                )
                .bind(("run_key", run_key.clone()))
                .bind(("receipt_key", receipt_key.clone()))
                .bind(("retained_before", retained_before as i64))
                .bind(("retained_after", retained_after as i64))
                .bind((
                    "run_payload",
                    serde_json::json!({
                        "owner_id": receipt.owner_id,
                        "run_id": receipt.run_id,
                        "retained_bytes": retained_after,
                    }),
                ))
                .bind(("receipt_payload", canonical_receipt_payload(&stored)?))
                .await?;
            if canonical_receipt_write_needs_retry(response)? {
                continue;
            }
            return Ok(stored);
        }
        Err(CanonicalReceiptStoreError::Conflict.into())
    }

    async fn list_canonical_tool_receipts(
        &self,
        owner_id: &str,
        run_id: &str,
    ) -> Result<Vec<CanonicalToolReceipt>> {
        let mut response = self
            .db
            .query(
                "SELECT VALUE data FROM canonical_tool_receipts
                 WHERE owner_id = $owner AND run_id = $run",
            )
            .bind(("owner", owner_id.to_string()))
            .bind(("run", run_id.to_string()))
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        let receipts = rows
            .into_iter()
            .map(|data| serde_json::from_str(&data))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(agent_threads::ordered_canonical_receipts(
            receipts, owner_id, run_id,
        )?)
    }

    async fn save_tool_admission_evidence(
        &self,
        evidence: &ToolAdmissionEvidence,
    ) -> Result<ToolAdmissionEvidence> {
        evidence.validate()?;
        let identity = format!("{}:{:?}", evidence.invocation_id, evidence.state);
        let record_key = crate::uar::persistence::tenant_storage_key(&evidence.owner_id, &identity);
        let new_admission = !evidence.state.is_terminal();
        let nonce = uuid::Uuid::new_v4().to_string();
        let payload = serde_json::json!({
            "owner_id": evidence.owner_id,
            "invocation_id": evidence.invocation_id,
            "state": format!("{:?}", evidence.state),
            "occurred_at": evidence.occurred_at,
            "data": serde_json::to_string(evidence)?,
        });
        let failures = epoch_write_errors(new_admission, || self.db
            .query(
                "BEGIN TRANSACTION;
                 IF $new_admission {
                     LET $epoch = (SELECT * FROM type::record('checkpoint_runtime_epochs',$runtime_epoch))[0];
                     IF $epoch = NONE {
                         CREATE type::record('checkpoint_runtime_epochs',$runtime_epoch)
                             SET epoch=$runtime_epoch, state='active', checkpoint_fence=0, claim_fence=0, admission_fence=$nonce;
                     } ELSE {
                         IF $epoch.state != 'active' { THROW 'supervisor_epoch_closed'; };
                         UPDATE type::record('checkpoint_runtime_epochs',$runtime_epoch) SET admission_fence=$nonce;
                     };
                     LET $old = (SELECT * FROM type::record('tool_admission_evidence',$record_key))[0];
                     IF $old = NONE { CREATE type::record('tool_admission_evidence',$record_key) CONTENT $payload; }
                     ELSE IF $old.data != $payload.data { THROW 'uar_admission_evidence_conflict'; };
                 } ELSE {
                     CREATE type::record('tool_admission_evidence',$record_key) CONTENT $payload;
                 };
                 COMMIT TRANSACTION;",
            )
            .bind(("record_key", record_key.clone()))
            .bind(("runtime_epoch", evidence.runtime_epoch.clone()))
            .bind(("new_admission", new_admission))
            .bind(("nonce", nonce.clone()))
            .bind(("payload", payload.clone()))).await?;
        // A cancelled transaction can place NotExecuted before the deliberate
        // refusal. Never let duplicate-evidence readback mask a closed epoch.
        if failures
            .values()
            .any(|error| error.to_string().contains("supervisor_epoch_closed"))
        {
            return Err(
                crate::uar::persistence::checkpoint_resume::CheckpointResumeError::ExecutorClosed
                    .into(),
            );
        }
        // An idempotent admission is acknowledged inside the fenced transaction.
        // A failed fence cannot borrow a previously committed invocation's authority.
        if new_admission && !failures.is_empty() {
            anyhow::bail!("Tool admission evidence transaction did not establish an active epoch");
        }
        match failures.is_empty() {
            true => Ok(evidence.clone()),
            false => {
                let stored = self
                    .list_tool_admission_evidence(&evidence.owner_id)
                    .await?;
                let stored = stored.into_iter().find(|stored| {
                    stored.invocation_id == evidence.invocation_id && stored.state == evidence.state
                });
                let Some(stored) = stored else {
                    anyhow::bail!("Tool admission evidence write failed");
                };
                anyhow::ensure!(stored == *evidence, "Conflicting tool admission evidence");
                Ok(stored)
            }
        }
    }

    async fn list_tool_admission_evidence(
        &self,
        owner_id: &str,
    ) -> Result<Vec<ToolAdmissionEvidence>> {
        let mut response = self
            .db
            .query(
                "SELECT VALUE data FROM tool_admission_evidence
                 WHERE owner_id = $owner ORDER BY occurred_at, invocation_id, state",
            )
            .bind(("owner", owner_id.to_string()))
            .await?
            .check()?;
        let rows: Vec<String> = response.take(0)?;
        rows.into_iter()
            .map(|row| Ok(serde_json::from_str(&row)?))
            .collect()
    }

    // Session Management
    fn subscribe_persisted_session_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.session_changes.subscribe())
    }

    async fn next_persisted_session_expiry(
        &self,
        idle_timeout: chrono::Duration,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        if idle_timeout < chrono::Duration::zero() {
            return Ok(None);
        }
        let mut response = self
            .db
            .query("SELECT VALUE last_activity FROM sessions")
            .await?;
        let values: Vec<surrealdb::types::Value> = response.take(0)?;
        let now = chrono::Utc::now();
        Ok(values
            .into_iter()
            .filter_map(|value| {
                let json = surreal_to_json(value).ok()?;
                let text = json.as_str()?;
                let activity = chrono::DateTime::parse_from_rfc3339(text)
                    .ok()?
                    .with_timezone(&chrono::Utc);
                let deadline = activity + idle_timeout;
                (deadline > now).then_some(deadline)
            })
            .min())
    }

    async fn save_session(&self, session: &Session) -> Result<()> {
        let key = crate::uar::persistence::session_storage_key(session.owner_id(), session.id());
        let next = session.to_state();
        let payload = tenant_record_payload(&next, session.id())?;
        let query = if next.is_history_protected() {
            let mut response = self.db.query("SELECT * FROM type::record('sessions', $key)")
                .bind(("key", key.clone()))
                .await?
                .check()?;
            let rows: Vec<surrealdb::types::Value> = response.take(0)?;
            let baseline = rows.into_iter().next()
                .ok_or_else(|| anyhow::anyhow!("protected history base missing"))?;
            let committed = from_db_value(restore_tenant_record_id(surreal_to_json(baseline.clone())?))?;
            next.validate_save_over(Some(&committed))?;
            self.db.query(
                "UPDATE type::record('sessions', $key) CONTENT $payload
                 WHERE $this = $baseline RETURN AFTER",
            )
            .bind(("baseline", baseline))
        } else {
            self.db.query(
                "UPSERT type::record('sessions', $key) CONTENT $payload
                 WHERE protected_history IS NONE OR protected_history IS NULL RETURN AFTER",
            )
        };
        let mut response = query.bind(("key", key)).bind(("payload", payload)).await?.check()?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        anyhow::ensure!(rows.len() == 1, "protected history save conflict");
        self.session_changes.send_modify(|generation| {
            *generation = generation.saturating_add(1);
        });
        Ok(())
    }

    async fn load_session(&self, owner_id: &str, id: &str) -> Result<Option<Session>> {
        let key = crate::uar::persistence::session_storage_key(owner_id, id);
        if let Some(value) = self.fetch_one("sessions", &key).await? {
            let session: Session = from_db_value(restore_tenant_record_id(value))?;
            anyhow::ensure!(
                session.owner_id() == owner_id && session.id() == id,
                "Session partition mismatch"
            );
            return Ok(Some(session));
        }
        if owner_id != crate::session::ANONYMOUS_SESSION_OWNER {
            return Ok(None);
        }
        let Some(legacy) = self.fetch_one("sessions", id).await? else {
            return Ok(None);
        };
        let session: Session = from_db_value(legacy)?;
        if session.owner_id() != crate::session::ANONYMOUS_SESSION_OWNER || session.id() != id {
            return Ok(None);
        }
        self.save_session(&session).await?;
        let _: Option<surrealdb::types::Value> = self.db.delete(("sessions", id)).await?;
        Ok(Some(session))
    }

    async fn list_sessions(&self, owner_id: &str) -> Result<Vec<Session>> {
        let mut response = self
            .db
            .query("SELECT * FROM sessions WHERE owner_id = $owner ORDER BY logical_id")
            .bind(("owner", owner_id.to_string()))
            .await?
            .check()?;
        let rows: Vec<serde_json::Value> = response.take(0)?;
        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            let session: Session = from_db_value(restore_tenant_record_id(row))?;
            anyhow::ensure!(session.owner_id() == owner_id, "Session partition mismatch");
            sessions.push(session);
        }
        Ok(sessions)
    }

    async fn delete_session(&self, owner_id: &str, id: &str) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        if self.load_session(owner_id, id).await?.is_none() {
            return Ok(false);
        }
        let key = crate::uar::persistence::session_storage_key(owner_id, id);
        let _: Option<surrealdb::types::Value> = self.db.delete(("sessions", key)).await?;
        // Accounting and tool evidence have independent host lifecycles. A
        // session identifier alone cannot authorize their deletion.
        if owner_id == crate::session::ANONYMOUS_SESSION_OWNER {
            self.write_conversation_policy_under_fence(owner_id, id, None)
                .await?;
        } else {
            let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
            let _: Option<surrealdb::types::Value> = self
                .db
                .delete(("principal_conversation_policies", key))
                .await?;
        }
        self.session_changes.send_modify(|generation| {
            *generation = generation.saturating_add(1);
        });
        Ok(true)
    }

    async fn list_expired_sessions(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(String, String)>> {
        let mut response = self
            .db
            .query("SELECT id, logical_id, last_activity, owner_id FROM sessions")
            .await?;
        let rows: Vec<surrealdb::types::Value> = response.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;

        let mut expired = Vec::new();
        for row in rows {
            let json = surreal_to_json(row)?;
            let Some(owner_id) = json.get("owner_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(last_activity_str) = json.get("last_activity").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(last_activity) = chrono::DateTime::parse_from_rfc3339(last_activity_str) else {
                continue;
            };
            if last_activity < cutoff {
                // Extract the logical session id from the SurrealDB record id.
                // Records are stored with tenant_storage_key which produces
                // "len:owner_id:session_id"; the logical_id field carries the
                // original session id when present.
                let session_id = json
                    .get("logical_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| json.get("id").and_then(|v| v.as_str()).map(str::to_string));
                if let Some(session_id) = session_id {
                    expired.push((owner_id.to_string(), session_id));
                }
            }
        }
        Ok(expired)
    }

    async fn save_conversation_policy(
        &self,
        record: &crate::uar::domain::policy::ConversationPolicyRecord,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&record.owner_id).await;
        self.write_conversation_policy_under_fence(&record.owner_id, &record.conversation_id, Some(record)).await
    }

    async fn load_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Option<crate::uar::domain::policy::ConversationPolicyRecord>> {
        if let Some(record) = self
            .fetch_tenant_record("conversation_policies", owner_id, conversation_id)
            .await?
        {
            let record: crate::uar::domain::policy::ConversationPolicyRecord = from_db_value(record)?;
            anyhow::ensure!(record.owner_id == owner_id && record.conversation_id == conversation_id,
                "conversation policy partition mismatch");
            return Ok(Some(record));
        }
        if owner_id != crate::session::ANONYMOUS_SESSION_OWNER {
            return Ok(None);
        }
        let Some(legacy) = self
            .fetch_one("conversation_policies", conversation_id)
            .await?
        else {
            return Ok(None);
        };
        let record: crate::uar::domain::policy::ConversationPolicyRecord = from_db_value(legacy)?;
        if record.owner_id != crate::session::ANONYMOUS_SESSION_OWNER
            || record.conversation_id != conversation_id
        {
            return Ok(None);
        }
        Ok(Some(record))
    }

    async fn delete_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        self.write_conversation_policy_under_fence(owner_id, conversation_id, None).await
    }

    async fn save_principal_conversation_policy(
        &self,
        record: &crate::uar::domain::policy::ConversationPolicyRecord,
        expected: Option<&crate::uar::domain::policy::RunPolicy>,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&record.owner_id).await;
        let key =
            crate::uar::persistence::tenant_storage_key(&record.owner_id, &record.conversation_id);
        let payload = tenant_record_payload(record, &record.conversation_id)?;
        if let Some(expected) = expected {
            let mut response = self.db.query("UPDATE type::record('principal_conversation_policies', $key) CONTENT $payload WHERE policy = $expected RETURN AFTER")
                .bind(("key", key)).bind(("payload", payload))
                .bind(("expected", serde_json::to_value(expected)?)).await?;
            let rows: Vec<surrealdb::types::Value> = response.take(0)?;
            Ok(rows.len() == 1)
        } else {
            // CREATE never overwrites an interleaved first save. An uncertain
            // backend failure remains an error, not a fabricated conflict result.
            self.db
                .query(
                    "CREATE type::record('principal_conversation_policies', $key) CONTENT $payload",
                )
                .bind(("key", key))
                .bind(("payload", payload))
                .await?
                .check()?;
            Ok(true)
        }
    }

    async fn load_principal_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Option<crate::uar::domain::policy::ConversationPolicyRecord>> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, conversation_id);
        // This table has no legacy records. Do not use the legacy-migrating helpers.
        let mut response = self
            .db
            .query("SELECT * FROM type::record('principal_conversation_policies', $key)")
            .bind(("key", key))
            .await?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        let record = rows.into_iter().next().map(surreal_to_json).transpose()?;
        from_db_opt(record.map(restore_tenant_record_id))
    }

    async fn save_user_prompt_caching_settings(
        &self,
        settings: &UserPromptCachingSettings,
    ) -> Result<()> {
        let payload = to_db_value(settings)?;
        let _: Option<surrealdb::types::Value> = self
            .db
            .upsert(("user_prompt_caching_settings", settings.user_id.clone()))
            .content(payload)
            .await?;
        Ok(())
    }

    async fn load_user_prompt_caching_settings(
        &self,
        principal_id: &str,
    ) -> Result<Option<UserPromptCachingSettings>> {
        from_db_opt(
            self.fetch_one("user_prompt_caching_settings", principal_id)
                .await?,
        )
    }

    // Skill Management
    async fn save_skill(&self, skill: &Skill, embedding: &[f32]) -> Result<()> {
        // We need to store embedding alongside skill.
        // Create a wrapper struct
        #[derive(Serialize, Deserialize)]
        struct SkillRecord {
            #[serde(flatten)]
            skill: Skill,
            embedding: Vec<f32>,
        }

        let record = SkillRecord {
            skill: skill.clone(),
            embedding: embedding.to_vec(),
        };
        let payload = to_db_value(&record)?;

        let _: Option<surrealdb::types::Value> = self
            .db
            .upsert(("skills", skill.skill_id.clone()))
            .content(payload)
            .await?;
        Ok(())
    }

    async fn create_skill_if_absent(&self, skill: &Skill, embedding: &[f32]) -> Result<bool> {
        #[derive(Serialize, Deserialize)]
        struct SkillRecord {
            #[serde(flatten)]
            skill: Skill,
            embedding: Vec<f32>,
        }

        let payload = to_db_value(&SkillRecord {
            skill: skill.clone(),
            embedding: embedding.to_vec(),
        })?;
        let response = self
            .db
            .query(
                "BEGIN TRANSACTION;
                 LET $old = (SELECT * FROM type::record('skills', $key))[0];
                 IF $old != NONE { THROW 'uar_skill_exists'; };
                 CREATE type::record('skills', $key) CONTENT $payload;
                 COMMIT TRANSACTION;",
            )
            .bind(("key", skill.skill_id.clone()))
            .bind(("payload", payload))
            .await?;
        let mut response = response;
        let errors = response.take_errors();
        if errors
            .values()
            .any(|error| error.to_string().contains("uar_skill_exists"))
        {
            return Ok(false);
        }
        if let Some((_, error)) = errors.into_iter().next() {
            return Err(error.into());
        }
        Ok(true)
    }

    async fn update_skill_selection(
        &self,
        skill_id: &str,
        enabled: bool,
        scoped_config: &[crate::uar::domain::skills::ScopedSkillConfig],
    ) -> Result<bool> {
        let fields = to_db_value(&serde_json::json!({
            "enabled": enabled,
            "scoped_config": scoped_config,
        }))?;
        let updated: Option<surrealdb::types::Value> =
            self.db.update(("skills", skill_id)).merge(fields).await?;
        Ok(updated.is_some())
    }

    async fn search_skills(&self, query_vec: &[f32], limit: usize) -> Result<Vec<SkillMatch>> {
        // Fallback: Fetch all, compute cosine similarity in memory
        // Ideally use vector search plugin/feature if available.
        #[derive(Deserialize)]
        struct SkillRecord {
            #[serde(flatten)]
            skill: Skill,
            embedding: Vec<f32>,
        }

        let skills_raw = self.fetch_all("skills").await?;
        let skills: Vec<SkillRecord> = from_db_vec(skills_raw)?;

        let mut matches: Vec<SkillMatch> = skills
            .into_iter()
            .map(|s| {
                let score = cosine_similarity(&s.embedding, query_vec);
                SkillMatch {
                    skill: s.skill,
                    score,
                }
            })
            .collect();

        // Sort descending
        matches.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        matches.truncate(limit);

        Ok(matches)
    }

    async fn load_skill(&self, id: &str) -> Result<Option<Skill>> {
        let skill: Option<Skill> = from_db_opt(self.fetch_one("skills", id).await?)?;
        anyhow::ensure!(skill.as_ref().is_none_or(|row| row.skill_id == id), "skill_storage_identity_conflict");
        Ok(skill)
    }

    async fn list_skills(&self) -> Result<Vec<Skill>> {
        #[derive(Deserialize)]
        struct SkillRecord {
            #[serde(flatten)]
            skill: Skill,
            #[allow(dead_code)]
            embedding: Vec<f32>,
        }

        let records_raw = self.fetch_all("skills").await?;
        let records: Vec<SkillRecord> = from_db_vec(records_raw)?;
        Ok(records.into_iter().map(|r| r.skill).collect())
    }

    async fn delete_skill(&self, id: &str) -> Result<()> {
        let _: Option<surrealdb::types::Value> = self.db.delete(("skills", id)).await?;
        Ok(())
    }

    // Knowledge Base Management
    async fn save_knowledge_base(&self, kb: &KnowledgeBase) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&kb.owner_id).await;
        ingestion_records::save_kb(self, kb).await
    }

    async fn get_knowledge_chunk(&self, owner_id: &str, id: uuid::Uuid) -> Result<Option<KnowledgeChunk>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let row: Option<KnowledgeChunk> = from_db_opt(self.fetch_tenant_record(
            namespace.table("knowledge_chunks"), owner_id, &id.to_string(),
        ).await?)?;
        Ok(row.filter(|chunk| chunk.owner_id == owner_id && chunk.id == id))
    }

    async fn save_chunk(&self, chunk: &KnowledgeChunk) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&chunk.owner_id).await;
        if self
            .get_knowledge_base(&chunk.owner_id, &chunk.kb_id)
            .await?
            .is_none()
        {
            anyhow::bail!("knowledge base is not accessible to chunk owner");
        }
        if let Some(document_id) = &chunk.document_id
            && self
                .get_document(&chunk.owner_id, document_id)
                .await?
                .is_none()
        {
            anyhow::bail!("knowledge document is not accessible to chunk owner");
        }
        ingestion_records::save_member(
            self,
            "knowledge_chunks",
            &chunk.owner_id,
            &chunk.kb_id,
            &chunk.id.to_string(),
            chunk,
        )
        .await
    }

    async fn search_knowledge(
        &self,
        owner_id: &str,
        query_vec: &[f32],
        limit: usize,
        min_score: f32,
    ) -> Result<Vec<KnowledgeMatch>> {
        ingestion_records::search_in_space(self, owner_id, None, query_vec, limit, min_score, None)
            .await
    }

    // Agent Persistence
    async fn save_agent(&self, agent: &crate::uar::domain::artifact::AgentArtifact) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        let payload = to_db_value(agent)?;
        let _: Option<surrealdb::types::Value> = self
            .db
            .upsert(("agents", agent.id.clone()))
            .content(payload)
            .await?;
        Ok(())
    }

    async fn load_agent(
        &self,
        id: &str,
    ) -> Result<Option<crate::uar::domain::artifact::AgentArtifact>> {
        let agent = self.fetch_one("agents", id).await?;
        from_db_opt(agent)
    }

    async fn save_agent_if_unchanged(
        &self,
        expected: &crate::uar::domain::artifact::AgentArtifact,
        updated: &crate::uar::domain::artifact::AgentArtifact,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        anyhow::ensure!(expected.id == updated.id, "Agent update identity mismatch");
        let Some(mut baseline) = self.fetch_one("agents", &expected.id).await? else {
            return Ok(false);
        };
        let current: crate::uar::domain::artifact::AgentArtifact = from_db_value(baseline.clone())?;
        if serde_json::to_value(current)? != serde_json::to_value(expected)? {
            return Ok(false);
        }
        baseline
            .as_object_mut()
            .context("Agent record must be an object")?
            .remove("id");
        let mut payload = to_db_value(updated)?;
        payload
            .as_object_mut()
            .context("Agent update must be an object")?
            .remove("id");
        let mut response = self.db.query("UPDATE type::record('agents', $id) CONTENT $payload WHERE object::remove($this, 'id') = $baseline RETURN AFTER")
            .bind(("id", expected.id.clone())).bind(("payload", payload)).bind(("baseline", baseline)).await?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        Ok(rows.len() == 1)
    }

    async fn load_agent_by_name(
        &self,
        name: &str,
    ) -> Result<Option<crate::uar::domain::artifact::AgentArtifact>> {
        let sql = "SELECT * FROM agents WHERE metadata.title = $name LIMIT 1";
        let mut response = self.db.query(sql).bind(("name", name.to_string())).await?;
        let rows: Vec<surrealdb::types::Value> = response.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        let agent = rows.into_iter().next().map(surreal_to_json).transpose()?;
        from_db_opt(agent)
    }

    async fn list_agents(&self) -> Result<Vec<crate::uar::domain::artifact::AgentArtifact>> {
        let agents_raw = self.fetch_all("agents").await?;
        from_db_vec(agents_raw)
    }

    async fn delete_agent(&self, id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        let _: Option<surrealdb::types::Value> = self.db.delete(("agents", id)).await?;
        Ok(())
    }

    // A host using PersistenceLayer alone has not attached MemoryService.
    // Report this capability honestly instead of acknowledging a lost write.
    async fn save_memory(&self, _memory: &crate::uar::domain::memory::Memory) -> Result<()> {
        anyhow::bail!(
            "memory_service_required: attach the runtime MemoryService before saving memory"
        )
    }

    async fn search_memory(
        &self,
        _agent_id: Option<&str>,
        _query_vec: &[f32],
        _limit: usize,
        _min_score: f32,
    ) -> Result<Vec<crate::uar::domain::memory::MemoryMatch>> {
        anyhow::bail!(
            "memory_service_required: attach the runtime MemoryService before searching memory"
        )
    }

    // =========================================================================
    // Knowledge Base Retrieval Methods
    // =========================================================================

    async fn get_knowledge_base(&self, owner_id: &str, id: &str) -> Result<Option<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        from_db_opt(
            self.fetch_tenant_record(namespace.table("knowledge_bases"), owner_id, id)
                .await?,
        )
    }

    async fn get_knowledge_base_by_name(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let sql =
            "SELECT * FROM knowledge_bases WHERE owner_id = $owner_id AND name = $name LIMIT 1";
        let mut response = self
            .db
            .query(namespace.query(sql))
            .bind(("owner_id", owner_id.to_string()))
            .bind(("name", name.to_string()))
            .await?;
        let rows: Vec<surrealdb::types::Value> = response.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        let kb = rows.into_iter().next().map(surreal_to_json).transpose()?;
        from_db_opt(kb.map(restore_tenant_record_id))
    }

    async fn list_knowledge_bases(&self, owner_id: &str) -> Result<Vec<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let mut response = self
            .db
            .query(namespace.query("SELECT * FROM knowledge_bases WHERE owner_id = $owner_id"))
            .bind(("owner_id", owner_id.to_string()))
            .await?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        let rows = rows
            .into_iter()
            .map(surreal_to_json)
            .collect::<Result<Vec<_>>>()?;
        from_db_vec(restore_tenant_record_ids(rows))
    }

    async fn delete_knowledge_base(&self, owner_id: &str, id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        ingestion_records::delete(self, owner_id, id, true).await
    }

    // =========================================================================
    // Scoped Knowledge Search
    // =========================================================================

    async fn search_knowledge_scoped(
        &self,
        owner_id: &str,
        kb_ids: &[&str],
        query_vec: &[f32],
        limit: usize,
        min_score: f32,
    ) -> Result<Vec<KnowledgeMatch>> {
        ingestion_records::search_in_space(
            self,
            owner_id,
            Some(kb_ids),
            query_vec,
            limit,
            min_score,
            None,
        )
        .await
    }

    // =========================================================================
    // Document Tracking
    // =========================================================================

    async fn save_document(&self, doc: &KnowledgeDocument) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&doc.owner_id).await;
        if self
            .get_knowledge_base(&doc.owner_id, &doc.kb_id)
            .await?
            .is_none()
        {
            anyhow::bail!("knowledge base is not accessible to document owner");
        }
        ingestion_records::save_member(
            self,
            "knowledge_documents",
            &doc.owner_id,
            &doc.kb_id,
            &doc.id,
            doc,
        )
        .await
    }

    async fn get_document(&self, owner_id: &str, id: &str) -> Result<Option<KnowledgeDocument>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        from_db_opt(
            self.fetch_tenant_record(namespace.table("knowledge_documents"), owner_id, id)
                .await?,
        )
    }

    async fn list_documents(&self, owner_id: &str, kb_id: &str) -> Result<Vec<KnowledgeDocument>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let sql = "SELECT * FROM knowledge_documents WHERE owner_id = $owner_id AND kb_id = $kb_id ORDER BY created_at";
        let mut res = self
            .db
            .query(namespace.query(sql))
            .bind(("owner_id", owner_id.to_string()))
            .bind(("kb_id", kb_id.to_string()))
            .await?;
        let docs_raw: Vec<surrealdb::types::Value> = res.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        let docs_json: Vec<serde_json::Value> = docs_raw
            .into_iter()
            .map(surreal_to_json)
            .collect::<Result<_>>()?;
        from_db_vec(restore_tenant_record_ids(docs_json))
    }

    async fn count_documents(&self, owner_id: &str, kb_id: &str) -> Result<usize> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let sql = "SELECT count() AS c FROM knowledge_documents WHERE owner_id = $owner_id AND kb_id = $kb_id GROUP ALL";
        let mut res = self
            .db
            .query(namespace.query(sql))
            .bind(("owner_id", owner_id.to_string()))
            .bind(("kb_id", kb_id.to_string()))
            .await?;
        let rows: Vec<surrealdb::types::Value> = res.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        let count = rows
            .into_iter()
            .next()
            .and_then(|v| {
                let j = surreal_to_json(v).ok()?;
                j.get("c").and_then(|c| c.as_u64()).map(|n| n as usize)
            })
            .unwrap_or(0);
        Ok(count)
    }

    async fn update_document_status(
        &self,
        owner_id: &str,
        doc_id: &str,
        status: &DocumentStatus,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let sql = "UPDATE knowledge_documents SET status = $status, updated_at = time::now() WHERE owner_id = $owner_id AND (logical_id = $id OR id = type::record('knowledge_documents', $id))";
        self.db
            .query(namespace.query(sql))
            .bind(("id", doc_id.to_string()))
            .bind(("owner_id", owner_id.to_string()))
            .bind(("status", serde_json::to_value(status)?))
            .await?
            .check()?;
        Ok(())
    }

    async fn delete_document(&self, owner_id: &str, doc_id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        ingestion_records::delete(self, owner_id, doc_id, false).await
    }

    // =========================================================================
    // Settings Management
    // =========================================================================

    async fn upsert_settings_type(
        &self,
        st: &crate::uar::settings::schema::SettingsType,
    ) -> Result<uuid::Uuid> {
        let payload: serde_json::Value = serde_json::json!({
            "logical_id": st.id,
            "name": st.name,
            "key": st.key,
            "schema": st.schema,
            "created_at": st.created_at,
            "updated_at": st.updated_at,
        });
        self.db
            .query("UPSERT type::record('settings_types', $key) CONTENT $data")
            .bind(("key", st.key.clone()))
            .bind(("data", payload))
            .await
            .with_context(|| format!("upserting settings_type '{}'", st.key))?
            .check()?;
        // SurrealDB uses string record IDs; return st.id as the FK identifier.
        Ok(st.id)
    }

    async fn list_settings_types(&self) -> Result<Vec<crate::uar::settings::schema::SettingsType>> {
        let mut resp = self
            .db
            .query("SELECT * FROM settings_types")
            .await
            .context("listing settings_types")?;
        let rows: Vec<surrealdb::types::Value> = resp
            .take::<Vec<surrealdb::types::Value>>(0)
            .or_else(|e| {
                if e.to_string().contains("does not exist") {
                    Ok(vec![])
                } else {
                    Err(anyhow::anyhow!(e))
                }
            })
            .context("taking settings_types results")?;
        rows.into_iter()
            .map(|v| surreal_value_to_settings_type(surreal_to_json(v)?))
            .collect()
    }

    async fn get_settings_type(
        &self,
        key: &str,
    ) -> Result<Option<crate::uar::settings::schema::SettingsType>> {
        let mut resp = self
            .db
            .query("SELECT * FROM type::record('settings_types', $key)")
            .bind(("key", key.to_string()))
            .await
            .with_context(|| format!("get_settings_type({key})"))?;
        let rows: Vec<surrealdb::types::Value> = resp
            .take::<Vec<surrealdb::types::Value>>(0)
            .or_else(|e| {
                if e.to_string().contains("does not exist") {
                    Ok(vec![])
                } else {
                    Err(anyhow::anyhow!(e))
                }
            })
            .with_context(|| format!("taking settings_type({key})"))?;
        rows.into_iter()
            .next()
            .map(|v| surreal_value_to_settings_type(surreal_to_json(v)?))
            .transpose()
    }

    async fn upsert_setting(&self, setting: &crate::uar::settings::schema::Settings) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_setting_mutation(&setting.key).await;
        // The built-in skill-matching engine owns a dotted namespace.
        // Keep other dotted leaves on their original schemas, even when
        // a settings extension registers a longer prefix.
        let (type_key, leaf_key) = if setting.key == "skills.matching.engine" {
            ("skills.matching", "engine")
        } else {
            (
                setting.key.split('.').next().unwrap_or("unknown"),
                setting.key.splitn(2, '.').nth(1).unwrap_or(&setting.key),
            )
        };
        if let Some(st) = self.get_settings_type(type_key).await? {
            // Free-form leaves need not have a corresponding property schema.
            if let Some(leaf_schema) = st
                .schema
                .get("properties")
                .and_then(|props| props.get(leaf_key))
                .or_else(|| st.schema.get("additionalProperties"))
            {
                validate_against_schema(&setting.data, leaf_schema, &setting.key)?;
            }
        }

        let record_id = settings_record_id(&setting.key)?;
        let payload: serde_json::Value = serde_json::json!({
            "logical_id": setting.id,
            "settings_type_id": setting.settings_type_id,
            "settings_type_key": type_key,
            "name": setting.name,
            "key": setting.key,
            "data": setting.data,
            "parent_id": setting.parent_id,
            "created_at": setting.created_at,
            "updated_at": setting.updated_at,
        });
        self.db
            .query("UPSERT type::record('settings', $rid) CONTENT $data")
            .bind(("rid", record_id))
            .bind(("data", payload))
            .await
            .with_context(|| format!("upserting setting '{}'", setting.key))?
            .check()?;
        Ok(())
    }

    async fn get_setting(
        &self,
        key: &str,
    ) -> Result<Option<crate::uar::settings::schema::Settings>> {
        let record_id = settings_record_id(key)?;
        let mut resp = self
            .db
            .query("SELECT * FROM type::record('settings', $rid)")
            .bind(("rid", record_id))
            .await
            .with_context(|| format!("get_setting({key})"))?;
        let rows: Vec<surrealdb::types::Value> = resp
            .take::<Vec<surrealdb::types::Value>>(0)
            .or_else(|e| {
                if e.to_string().contains("does not exist") {
                    Ok(vec![])
                } else {
                    Err(anyhow::anyhow!(e))
                }
            })
            .with_context(|| format!("taking setting({key})"))?;
        let setting = rows.into_iter().next()
            .map(|v| surreal_value_to_setting(surreal_to_json(v)?)).transpose()?;
        anyhow::ensure!(key != "run_policy.global" || setting.as_ref().is_none_or(|row| row.key == key),
            "global policy record identity mismatch");
        Ok(setting)
    }

    async fn compare_and_swap_global_presentation_policy(
        &self,
        expected: &serde_json::Value,
        selection: &crate::uar::domain::policy::ResourceSelection,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        let next = presentations::global_policy_with_presentations(expected, selection)?;
        let mut response = self.db.query("UPDATE type::record('settings', 'run_policy_global') SET data = $next, updated_at = $updated WHERE key = 'run_policy.global' AND data = $expected RETURN AFTER")
            .bind(("next", next)).bind(("expected", expected.clone()))
            .bind(("updated", chrono::Utc::now().to_rfc3339())).await?;
        let rows: Vec<surrealdb::types::Value> = response.take(0)?;
        Ok(rows.len() == 1)
    }

    async fn list_settings(
        &self,
        type_key: Option<&str>,
        parent_id: Option<uuid::Uuid>,
    ) -> Result<Vec<crate::uar::settings::schema::Settings>> {
        let mut resp = self
            .db
            .query("SELECT * FROM settings")
            .await
            .context("listing settings")?;
        let rows: Vec<surrealdb::types::Value> = resp
            .take::<Vec<surrealdb::types::Value>>(0)
            .or_else(|e| {
                if e.to_string().contains("does not exist") {
                    Ok(vec![])
                } else {
                    Err(anyhow::anyhow!(e))
                }
            })
            .context("taking settings results")?;

        let all: Vec<crate::uar::settings::schema::Settings> = rows
            .into_iter()
            .map(|v| surreal_value_to_setting(surreal_to_json(v)?))
            .collect::<Result<_>>()?;

        let filtered = all.into_iter().filter(|s| {
            let type_ok = type_key
                .map(|tk| s.key.starts_with(&format!("{tk}.")))
                .unwrap_or(true);
            let parent_ok = parent_id
                .map(|pid| s.parent_id == Some(pid))
                .unwrap_or(true);
            type_ok && parent_ok
        });

        Ok(filtered.collect())
    }

    async fn delete_setting(&self, key: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_setting_mutation(key).await;
        let record_id = settings_record_id(key)?;
        self.db
            .query("DELETE type::record('settings', $rid)")
            .bind(("rid", record_id))
            .await
            .with_context(|| format!("delete_setting({key})"))?
            .check()?;
        Ok(())
    }

    // =========================================================================
    // Chat Attachment Storage
    // =========================================================================

    async fn insert_attachment(
        &self,
        meta: &crate::uar::persistence::AttachmentMeta,
    ) -> Result<()> {
        use serde::{Deserialize, Serialize};
        #[derive(Serialize, Deserialize)]
        struct AttachRecord {
            id: String,
            session_id: String,
            filename: String,
            content_type: String,
            file_path: String,
            file_size: i64,
            is_image: bool,
            text_content: Option<String>,
            created_at: chrono::DateTime<chrono::Utc>,
        }
        let record = AttachRecord {
            id: meta.id.clone(),
            session_id: meta.session_id.clone(),
            filename: meta.filename.clone(),
            content_type: meta.content_type.clone(),
            file_path: meta.file_path.clone(),
            file_size: meta.file_size,
            is_image: meta.is_image,
            text_content: meta.text_content.clone(),
            created_at: meta.created_at,
        };
        self.db
            .query("CREATE type::record('chat_attachments', $id) CONTENT $data")
            .bind(("id", meta.id.clone()))
            .bind((
                "data",
                serde_json::to_value(&record).context("serialize attach record")?,
            ))
            .await
            .context("insert_attachment")?;
        Ok(())
    }

    async fn get_attachment(
        &self,
        id: &str,
    ) -> Result<Option<crate::uar::persistence::AttachmentMeta>> {
        let id_owned = id.to_string();
        let mut res = self
            .db
            .query("SELECT * FROM type::record('chat_attachments', $id)")
            .bind(("id", id_owned))
            .await
            .context("get_attachment")?;
        let val: Option<serde_json::Value> = none_when_table_missing(res.take(0))?;
        match val {
            None => Ok(None),
            Some(v) => Ok(Some(surreal_json_to_attachment_meta(v)?)),
        }
    }

    async fn list_attachments_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::uar::persistence::AttachmentMeta>> {
        let sid_owned = session_id.to_string();
        let mut res = self
            .db
            .query("SELECT * FROM chat_attachments WHERE session_id = $sid ORDER BY created_at ASC")
            .bind(("sid", sid_owned))
            .await
            .context("list_attachments_for_session")?;
        let vals: Vec<serde_json::Value> = empty_when_table_missing(res.take(0))?;
        vals.into_iter()
            .map(surreal_json_to_attachment_meta)
            .collect()
    }

    // =========================================================================
    // Checkpoint Persistence
    // =========================================================================

    async fn register_supervisor_domain(
        &self,
        registration: &crate::uar::runtime::supervisor::SupervisorRegistration,
    ) -> Result<()> {
        supervisor_records::register(self, registration).await
    }
    async fn load_supervisor_domain(
        &self,
        epoch: &str,
    ) -> Result<Option<crate::uar::runtime::supervisor::SupervisorRegistration>> {
        supervisor_records::load_domain(self, epoch).await
    }
    async fn create_supervisor_challenge(
        &self,
        challenge: &crate::uar::runtime::supervisor::SupervisorChallenge,
    ) -> Result<()> {
        supervisor_records::create_challenge(self, challenge).await
    }
    async fn load_supervisor_challenge(
        &self,
        id: &str,
    ) -> Result<Option<crate::uar::runtime::supervisor::SupervisorChallenge>> {
        supervisor_records::load_challenge(self, id).await
    }
    async fn commit_supervisor_checkpoint_exclusion(
        &self,
        proof: &crate::uar::runtime::supervisor::VerifiedSupervisorExclusion,
    ) -> Result<()> {
        supervisor_records::checkpoint_exclusion(self, proof).await
    }

    fn supports_durable_checkpoint_resume(&self) -> bool {
        self.durable_instances
    }

    async fn save_resumable_checkpoint(
        &self,
        envelope: &crate::uar::persistence::checkpoint_resume::CheckpointResumeEnvelope,
    ) -> Result<()> {
        checkpoint_records::save(self, envelope).await
    }

    async fn load_checkpoint_resume(
        &self,
        owner: &str,
        run: &str,
        checkpoint: &str,
    ) -> Result<Option<crate::uar::persistence::checkpoint_resume::CheckpointResumeEnvelope>> {
        checkpoint_records::load(self, owner, run, checkpoint).await
    }

    async fn list_checkpoint_resumes(
        &self,
        owner: &str,
        run: &str,
    ) -> Result<Vec<crate::uar::persistence::checkpoint_resume::CheckpointResumeEnvelope>> {
        checkpoint_records::list(self, owner, run).await
    }

    async fn claim_checkpoint_resume(
        &self,
        envelope: &crate::uar::persistence::checkpoint_resume::CheckpointResumeEnvelope,
        claim: &crate::uar::persistence::checkpoint_resume::CheckpointContinuationClaim,
    ) -> Result<crate::uar::persistence::checkpoint_resume::CheckpointClaimOutcome> {
        checkpoint_records::claim(self, envelope, claim).await
    }

    async fn exclude_checkpoint_runtime_epoch(&self, epoch: &str) -> Result<()> {
        checkpoint_records::exclude_epoch(self, epoch).await
    }

    async fn save_checkpoint(
        &self,
        checkpoint: &crate::uar::runtime::checkpoint::Checkpoint,
    ) -> Result<()> {
        if !self.durable_instances {
            return Err(
                crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported
                    .into(),
            );
        }
        checkpoint.validate_integrity()?;
        let mut payload = to_db_value(checkpoint)?;
        // Store a redundant `_cp_id` field so list queries can recover the id
        // even when the SurrealDB driver serializes the RecordId opaquely.
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "_cp_id".to_string(),
                serde_json::Value::String(checkpoint.id.clone()),
            );
        }
        let _: Option<surrealdb::types::Value> = self
            .db
            .upsert(("checkpoints", checkpoint.id.clone()))
            .content(payload)
            .await
            .context("save_checkpoint")?;
        Ok(())
    }

    async fn load_checkpoint(
        &self,
        id: &str,
    ) -> Result<Option<crate::uar::runtime::checkpoint::Checkpoint>> {
        if !self.durable_instances {
            return Err(
                crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported
                    .into(),
            );
        }
        let raw = self.fetch_one("checkpoints", id).await?;
        match raw {
            None => Ok(None),
            Some(mut json) => {
                // RecordId round-trip may produce null for the id field depending on
                // the surrealdb driver version — restore it from the query parameter.
                if json.get("id").map_or(true, |v| v.is_null()) {
                    json["id"] = serde_json::Value::String(id.to_string());
                }
                let mut cp: crate::uar::runtime::checkpoint::Checkpoint =
                    serde_json::from_value(json).context("deserialise checkpoint")?;
                cp.restore_protected_values()?;
                Ok(Some(cp))
            }
        }
    }

    async fn list_checkpoints(
        &self,
        run_id: &str,
    ) -> Result<Vec<crate::uar::runtime::checkpoint::Checkpoint>> {
        if !self.durable_instances {
            return Err(
                crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported
                    .into(),
            );
        }
        let run_id_owned = run_id.to_string();
        let mut res = self
            .db
            .query("SELECT * FROM checkpoints WHERE run_id = $run_id ORDER BY created_at ASC")
            .bind(("run_id", run_id_owned))
            .await
            .context("list_checkpoints")?;
        let raw: Vec<surrealdb::types::Value> = res.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        raw.into_iter()
            .map(|v| {
                let mut json = surreal_to_json(v)?;
                // Restore id from the redundant _cp_id field if RecordId extraction returned null.
                if json.get("id").map_or(true, |v| v.is_null()) {
                    if let Some(fallback) = json
                        .get("_cp_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                    {
                        json["id"] = serde_json::Value::String(fallback);
                    }
                }
                let mut checkpoint: crate::uar::runtime::checkpoint::Checkpoint =
                    serde_json::from_value(json).map_err(anyhow::Error::from)?;
                checkpoint.restore_protected_values()?;
                Ok(checkpoint)
            })
            .collect()
    }

    // Cost Budget History (CH-07)
    async fn record_cost_entry(&self, scope: &str, scope_id: &str, cost_usd: f64) -> Result<()> {
        #[derive(Serialize)]
        struct CostLedgerRow {
            scope: String,
            scope_id: String,
            cost_usd: f64,
            recorded_at: chrono::DateTime<chrono::Utc>,
        }
        let row = CostLedgerRow {
            scope: scope.to_string(),
            scope_id: scope_id.to_string(),
            cost_usd,
            recorded_at: chrono::Utc::now(),
        };
        let payload = to_db_value(&row)?;
        let _: Option<surrealdb::types::Value> =
            self.db.create("cost_ledger").content(payload).await?;
        Ok(())
    }

    async fn list_cost_history(
        &self,
        scope: &str,
        scope_id: &str,
    ) -> Result<Vec<crate::uar::persistence::CostEntry>> {
        #[derive(Deserialize)]
        struct CostLedgerRow {
            scope: String,
            scope_id: String,
            cost_usd: f64,
            recorded_at: chrono::DateTime<chrono::Utc>,
        }
        let sql = "SELECT * FROM cost_ledger WHERE scope = $scope AND scope_id = $scope_id ORDER BY recorded_at";
        let mut res = self
            .db
            .query(sql)
            .bind(("scope", scope.to_string()))
            .bind(("scope_id", scope_id.to_string()))
            .await?;
        let raw: Vec<surrealdb::types::Value> = res.take(0).or_else(|e| {
            if e.to_string().contains("does not exist") {
                Ok(vec![])
            } else {
                Err(anyhow::anyhow!(e))
            }
        })?;
        let json: Vec<serde_json::Value> = raw
            .into_iter()
            .map(surreal_to_json)
            .collect::<Result<_>>()?;
        let rows: Vec<CostLedgerRow> = from_db_vec(json)?;
        Ok(rows
            .into_iter()
            .map(|r| crate::uar::persistence::CostEntry {
                scope: r.scope,
                scope_id: r.scope_id,
                cost_usd: r.cost_usd,
                recorded_at: r.recorded_at,
            })
            .collect())
    }
}

/// Convert a `surrealdb::types::Value` to a standard `serde_json::Value`.
///
/// `surrealdb_types::Value` implements `Serialize` but uses enum-variant JSON:
/// `{"Object": {"name": {"String": "Server"}, ...}}`, `{"Array": [...]}`, `"Null"`.
/// This function recursively unwraps those variants into flat standard JSON.
/// Convert a SurrealDB value into a JSON value. Public so the live-bus can
/// reuse the same serialization path used by every other persistence method.
pub fn value_to_json(v: surrealdb::types::Value) -> Result<serde_json::Value> {
    surreal_to_json(v)
}

pub(crate) fn surreal_to_json(v: surrealdb::types::Value) -> Result<serde_json::Value> {
    let raw = serde_json::to_value(&v).context("serialising surrealdb Value")?;
    Ok(unwrap_surreal_value(raw))
}

/// Recursively unwrap surrealdb_types enum-variant JSON into flat JSON.
///
/// Handles:
/// - `{"String": "foo"}` → `"foo"`
/// - `{"Object": {fields}}` → `{fields}` (each field recursively unwrapped)
/// - `{"Array": [...]}` → `[...]` (each element recursively unwrapped)
/// - `{"Integer": n}` / `{"Float": n}` / `{"Number": n}` → the numeric value
/// - `{"Bool": b}` → `b`
/// - `{"DateTime": s}` → `s`
/// - `{"Uuid": s}` / `{"RecordId": ...}` → handled as opaque string/object
/// - `"Null"` (string) / `null` → `null`
/// - Raw primitives (from nested serialization) → passed-through as-is
/// Emit tagged string content literally.
///
/// `{"String": s}` and the datetime/uuid wrappers carry DATA, never a unit
/// variant sentinel: a legitimate string "None" or "Null" must survive as a
/// string. Only plain untagged strings reach the sentinel mapping in
/// `unwrap_surreal_value`, and the derived serde serialization produces those
/// exclusively from `Value::None` / `Value::Null`.
fn unwrap_surreal_string(inner: serde_json::Value) -> serde_json::Value {
    use serde_json::Value as J;
    match inner {
        J::String(s) => J::String(s),
        other => unwrap_surreal_value(other),
    }
}

fn unwrap_surreal_value(v: serde_json::Value) -> serde_json::Value {
    use serde_json::Value as J;
    match v {
        // Unit variants of surrealdb::types::Value serialize as plain strings:
        // Value::Null -> "Null" and Value::None (the missing-value sentinel)
        // -> "None". Both become JSON null so typed Option fields deserialize
        // as None instead of inventing a value. Legitimate strings never
        // arrive untagged (they serialize as {"String": s}), so they are not
        // affected; see unwrap_surreal_string.
        J::String(ref s) if s == "Null" || s == "None" => J::Null,
        // Already a raw primitive — return as-is
        J::Bool(_) | J::Number(_) | J::Null | J::String(_) => v,
        J::Array(arr) => J::Array(arr.into_iter().map(unwrap_surreal_value).collect()),
        J::Object(map) => {
            // SurrealDB enum wrappers are single-key objects whose key is the variant name.
            if map.len() == 1 {
                let (variant, inner) = map.into_iter().next().unwrap();
                match variant.as_str() {
                    "String" | "DateTime" | "Datetime" | "Uuid" => unwrap_surreal_string(inner),
                    "Integer" | "Float" => unwrap_surreal_value(inner),
                    "Bool" => unwrap_surreal_value(inner),
                    "Object" => {
                        // inner is an JSON object of wrapped field values
                        if let J::Object(fields) = inner {
                            J::Object(
                                fields
                                    .into_iter()
                                    .map(|(k, v)| (k, unwrap_surreal_value(v)))
                                    .collect(),
                            )
                        } else {
                            unwrap_surreal_value(inner)
                        }
                    }
                    "Array" => {
                        if let J::Array(arr) = inner {
                            J::Array(arr.into_iter().map(unwrap_surreal_value).collect())
                        } else {
                            unwrap_surreal_value(inner)
                        }
                    }
                    // RecordId: {"tb": "<table>", "id": <wrapped-id>} or
                    // {"table": "<table>", "key": <wrapped-id>} depending on
                    // surrealdb crate version.
                    // Extract the inner `id` field so that record IDs round-trip
                    // back to their original string/number value.
                    "RecordId" => {
                        if let J::Object(ref fields) = inner {
                            if let Some(id_val) = fields.get("id").or_else(|| fields.get("key")) {
                                let extracted = unwrap_surreal_value(id_val.clone());
                                if !matches!(extracted, J::Null) {
                                    return extracted;
                                }
                            }
                        }
                        J::Null
                    }
                    // Uuid wraps a UUID string directly — emitted literally
                    // by the merged string arm above.
                    // Bytes, Regexp, Range — not meaningful as application values.
                    "Bytes" | "Regexp" | "Range" => J::Null,
                    // Unknown single-key variant — recurse into the inner value
                    _ => unwrap_surreal_value(inner),
                }
            } else {
                // Multi-key object — just recurse into each field (shouldn't normally occur
                // at the top variant level but supports future-proofing)
                J::Object(
                    map.into_iter()
                        .map(|(k, v)| (k, unwrap_surreal_value(v)))
                        .collect(),
                )
            }
        }
    }
}

// =============================================================================
// SurrealDB row → domain type adapters
// =============================================================================
//
// SurrealDB returns record IDs in its own format (a Thing struct that serialises
// as e.g. `{"tb":"settings_types","id":{"String":"server"}}`) rather than a
// Uuid. We use lightweight sub-structs that accept serde_json::Value and convert
// to our domain types without touching the public API structs.

/// Convert a raw SurrealDB JSON value to `SettingsType`.
fn surreal_value_to_settings_type(
    v: serde_json::Value,
) -> Result<crate::uar::settings::schema::SettingsType> {
    use serde_json::Value as V;
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("expected object, got: {v}"))?;

    // The key is the SurrealDB record identifier sub-field (String variant).
    let key = obj.get("key").and_then(V::as_str).unwrap_or("").to_string();

    let name = obj
        .get("name")
        .and_then(V::as_str)
        .unwrap_or(&key)
        .to_string();

    let schema = obj
        .get("schema")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    let created_at = obj
        .get("created_at")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_else(chrono::Utc::now);

    let updated_at = obj
        .get("updated_at")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    Ok(crate::uar::settings::schema::SettingsType {
        id: settings_uuid(obj.get("logical_id"), "type", &key),
        name,
        key,
        schema,
        created_at,
        updated_at,
    })
}

// Older key-addressed rows lack logical IDs. Preserve a deterministic identity
// across reads, while new writes retain their actual UUID and foreign key.
fn settings_uuid(value: Option<&serde_json::Value>, namespace: &str, key: &str) -> uuid::Uuid {
    if let Some(id) = value
        .and_then(serde_json::Value::as_str)
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
    {
        return id;
    }
    let digest = Sha256::digest(format!("uar-settings:{namespace}:{key}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

/// Convert a raw SurrealDB JSON value to `Settings`.
fn surreal_value_to_setting(
    v: serde_json::Value,
) -> Result<crate::uar::settings::schema::Settings> {
    use serde_json::Value as V;
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("expected object, got: {v}"))?;

    let key = obj.get("key").and_then(V::as_str).unwrap_or("").to_string();

    let name = obj
        .get("name")
        .and_then(V::as_str)
        .unwrap_or(&key)
        .to_string();

    let data = obj.get("data").cloned().unwrap_or(serde_json::Value::Null);

    let parent_id: Option<uuid::Uuid> = obj
        .get("parent_id")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let created_at = obj
        .get("created_at")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_else(chrono::Utc::now);

    let updated_at = obj
        .get("updated_at")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    Ok(crate::uar::settings::schema::Settings {
        id: settings_uuid(obj.get("logical_id"), "setting", &key),
        settings_type_id: settings_uuid(
            obj.get("settings_type_id"),
            "type",
            obj.get("settings_type_key")
                .and_then(V::as_str)
                .unwrap_or_else(|| key.split('.').next().unwrap_or("")),
        ),
        name,
        key,
        data,
        parent_id,
        created_at,
        updated_at,
    })
}

// =============================================================================
// Helper: JSON Schema validation
// =============================================================================

/// Validate `data` against a JSON Schema using the `jsonschema` crate (v0.29 API).
fn validate_against_schema(
    data: &serde_json::Value,
    schema: &serde_json::Value,
    setting_key: &str,
) -> Result<()> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|e| anyhow::anyhow!("Invalid JSON Schema for setting '{setting_key}': {e}"))?;
    let errors: Vec<String> = validator.iter_errors(data).map(|e| e.to_string()).collect();
    if !errors.is_empty() {
        return Err(anyhow::anyhow!(
            "Setting '{}' data failed JSON Schema validation:\n{}",
            setting_key,
            errors.join("\n")
        ));
    }
    Ok(())
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    let dot_product: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let norm_a = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b = b.iter().map(|x| x * x).sum::<f32>().sqrt();

    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        dot_product / (norm_a * norm_b)
    }
}

/// Stale-index self-identification (fix-embeddings-fastembed, design D4):
/// chunks ingested before real embedding inference landed carry zero-vector
/// embeddings and can never match anything. Instead of silently returning
/// empty results, name the affected knowledge bases and point at re-ingestion.
fn warn_zero_norm_chunks(chunks: &[KnowledgeChunk]) {
    let mut stale_kbs: Vec<&str> = chunks
        .iter()
        .filter(|c| c.embedding.iter().all(|x| *x == 0.0))
        .map(|c| c.kb_id.as_str())
        .collect();
    stale_kbs.sort_unstable();
    stale_kbs.dedup();
    if !stale_kbs.is_empty() {
        tracing::error!(
            knowledge_bases = %stale_kbs.join(", "),
            "knowledge base contains zero-vector (stale) chunk embeddings from a \
             pre-fix index — these chunks can never match; re-ingest the affected \
             documents (see the upgrade guide)"
        );
    }
}

fn surreal_json_to_attachment_meta(
    v: serde_json::Value,
) -> anyhow::Result<crate::uar::persistence::AttachmentMeta> {
    use anyhow::Context as _;
    let id = v["id"].as_str().unwrap_or_default().to_string();
    let session_id = v["session_id"].as_str().unwrap_or_default().to_string();
    let filename = v["filename"].as_str().unwrap_or_default().to_string();
    let content_type = v["content_type"].as_str().unwrap_or_default().to_string();
    let file_path = v["file_path"].as_str().unwrap_or_default().to_string();
    let file_size = v["file_size"].as_i64().unwrap_or(0);
    let is_image = v["is_image"].as_bool().unwrap_or(false);
    let text_content = v["text_content"].as_str().map(ToString::to_string);
    let created_at_str = v["created_at"].as_str().unwrap_or("1970-01-01T00:00:00Z");
    let created_at: chrono::DateTime<chrono::Utc> =
        chrono::DateTime::parse_from_rfc3339(created_at_str)
            .context("parse created_at")?
            .with_timezone(&chrono::Utc);
    Ok(crate::uar::persistence::AttachmentMeta {
        id,
        session_id,
        filename,
        content_type,
        file_path,
        file_size,
        is_image,
        text_content,
        created_at,
    })
}

#[cfg(test)]
mod tests {
    use super::unwrap_surreal_value;
    use serde_json::json;

    #[test]
    fn unwrap_record_id_supports_table_key_shape() {
        let value = json!({
            "RecordId": {
                "table": "knowledge_documents",
                "key": { "String": "doc-123" }
            }
        });

        assert_eq!(unwrap_surreal_value(value), json!("doc-123"));
    }

    #[tokio::test]
    async fn document_status_reaches_indexed_on_embedded_surrealdb() {
        use super::SurrealDbProvider;
        use crate::uar::domain::knowledge::{DocumentStatus, KnowledgeBase, KnowledgeDocument};
        use crate::uar::persistence::PersistenceLayer;

        let dir = tempfile::tempdir().expect("tempdir");
        let endpoint = format!("surrealkv://{}", dir.path().join("status.db").display());
        let provider = SurrealDbProvider::new(&endpoint, None, None, None, None)
            .await
            .expect("connect to embedded SurrealKV");
        let now = chrono::Utc::now().to_rfc3339();
        let kb = KnowledgeBase {
            id: "status-kb".into(),
            owner_id: "v1:k:issuer:i:7:fixture:local:s:12:status-owner".into(),
            name: "status-kb".into(),
            description: None,
            config: Default::default(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let document = KnowledgeDocument {
            id: "status-doc".into(),
            owner_id: kb.owner_id.clone(),
            kb_id: kb.id.clone(),
            filename: "status.txt".into(),
            file_path: None,
            mime_type: Some("text/plain".into()),
            chunk_count: 1,
            status: DocumentStatus::Pending,
            created_at: now.clone(),
            updated_at: now,
        };

        provider.save_knowledge_base(&kb).await.expect("save KB");
        provider
            .save_document(&document)
            .await
            .expect("save document");
        provider
            .update_document_status(&kb.owner_id, &document.id, &DocumentStatus::Indexed)
            .await
            .expect("update status to indexed");

        let indexed = provider
            .get_document(&kb.owner_id, &document.id)
            .await
            .expect("read updated document")
            .expect("document exists");
        assert_eq!(indexed.status, DocumentStatus::Indexed);
    }

    #[tokio::test]
    async fn knowledge_rows_with_identical_ids_remain_partitioned_by_owner() {
        use super::SurrealDbProvider;
        use crate::uar::domain::knowledge::{
            DocumentStatus, KnowledgeBase, KnowledgeChunk, KnowledgeDocument,
        };
        use crate::uar::persistence::PersistenceLayer;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("tenant_knowledge_test.db");
        let endpoint = format!("surrealkv://{}", db_path.display());
        let provider = SurrealDbProvider::new(&endpoint, None, None, None, None)
            .await
            .expect("connect to embedded SurrealKV");
        let now = chrono::Utc::now().to_rfc3339();
        let chunk_id = uuid::Uuid::new_v4();

        for owner in [
            "v1:k:issuer:i:7:fixture:local:s:5:alice",
            "v1:k:issuer:i:7:fixture:local:s:3:bob",
        ] {
            let kb = KnowledgeBase {
                id: "shared-kb-id".into(),
                owner_id: owner.into(),
                name: format!("{owner}-private"),
                description: None,
                config: Default::default(),
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            let document = KnowledgeDocument {
                id: "shared-doc-id".into(),
                owner_id: owner.into(),
                kb_id: kb.id.clone(),
                filename: format!("{owner}.txt"),
                file_path: None,
                mime_type: Some("text/plain".into()),
                chunk_count: 1,
                status: DocumentStatus::Indexed,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            let chunk = KnowledgeChunk {
                id: chunk_id,
                owner_id: owner.into(),
                kb_id: kb.id.clone(),
                document_id: Some(document.id.clone()),
                content: format!("{owner} secret"),
                metadata: None,
                embedding: vec![1.0],
                created_at: now.clone(),
            };

            provider.save_knowledge_base(&kb).await.expect("save KB");
            provider
                .save_document(&document)
                .await
                .expect("save document");
            provider.save_chunk(&chunk).await.expect("save chunk");
        }

        for owner in [
            "v1:k:issuer:i:7:fixture:local:s:5:alice",
            "v1:k:issuer:i:7:fixture:local:s:3:bob",
        ] {
            let kb = provider
                .get_knowledge_base(owner, "shared-kb-id")
                .await
                .expect("get KB")
                .expect("owned KB");
            assert_eq!(kb.owner_id, owner);
            let document = provider
                .get_document(owner, "shared-doc-id")
                .await
                .expect("get document")
                .expect("owned document");
            assert_eq!(document.owner_id, owner);
            let matches = provider
                .search_knowledge(owner, &[1.0], 10, -1.0)
                .await
                .expect("search chunks");
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].chunk.owner_id, owner);
            assert_eq!(matches[0].chunk.content, format!("{owner} secret"));
        }

        provider
            .delete_knowledge_base("v1:k:issuer:i:7:fixture:local:s:3:bob", "shared-kb-id")
            .await
            .expect("delete Bob KB");
        assert!(
            provider
                .get_knowledge_base("v1:k:issuer:i:7:fixture:local:s:5:alice", "shared-kb-id")
                .await
                .expect("get Alice KB after Bob deletion")
                .is_some()
        );
        assert_eq!(
            provider
                .search_knowledge("v1:k:issuer:i:7:fixture:local:s:5:alice", &[1.0], 10, -1.0)
                .await
                .expect("search Alice after Bob deletion")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn legacy_session_is_preserved_as_anonymous_without_becoming_claimable() {
        use super::{SurrealDbProvider, to_db_value};
        use crate::session::{ANONYMOUS_SESSION_OWNER, SessionStore};
        use crate::uar::persistence::PersistenceLayer;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("legacy_session_test.db");
        let endpoint = format!("surrealkv://{}", db_path.display());
        let provider = SurrealDbProvider::new(&endpoint, None, None, None, None)
            .await
            .expect("connect to embedded SurrealKV");
        let legacy_id = "legacy-session";
        let legacy = SessionStore::new().get_or_create(legacy_id);
        let mut payload = to_db_value(&legacy).expect("serialize legacy session");
        payload
            .as_object_mut()
            .expect("session object")
            .remove("owner_id");
        let _: Option<surrealdb::types::Value> = provider
            .client()
            .upsert(("sessions", legacy_id))
            .content(payload)
            .await
            .expect("write legacy row");

        assert!(
            provider
                .load_session("alice", legacy_id)
                .await
                .expect("authenticated lookup")
                .is_none(),
            "an authenticated caller must not claim an ownerless legacy row"
        );
        let loaded = provider
            .load_session(ANONYMOUS_SESSION_OWNER, legacy_id)
            .await
            .expect("anonymous lookup")
            .expect("legacy session preserved");
        assert_eq!(loaded.id(), legacy_id);
        assert_eq!(loaded.owner_id(), ANONYMOUS_SESSION_OWNER);
        assert!(
            provider
                .load_session(ANONYMOUS_SESSION_OWNER, legacy_id)
                .await
                .expect("migrated lookup")
                .is_some(),
            "lazy migration must remain readable"
        );
    }

    #[tokio::test]
    async fn cost_ledger_round_trips_against_a_real_embedded_db() {
        use super::SurrealDbProvider;
        use crate::uar::persistence::PersistenceLayer;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("cost_ledger_test.db");
        let endpoint = format!("surrealkv://{}", db_path.display());
        let provider = SurrealDbProvider::new(&endpoint, None, None, None, None)
            .await
            .expect("connect to embedded SurrealKV");

        provider
            .record_cost_entry("agent", "agent-1", 0.05)
            .await
            .expect("record first entry");
        provider
            .record_cost_entry("agent", "agent-1", 0.10)
            .await
            .expect("record second entry");
        provider
            .record_cost_entry("agent", "agent-2", 1.00)
            .await
            .expect("record unrelated-scope entry");

        let history = provider
            .list_cost_history("agent", "agent-1")
            .await
            .expect("list history");

        assert_eq!(history.len(), 2, "only agent-1's 2 entries, not agent-2's");
        assert_eq!(history[0].scope, "agent");
        assert_eq!(history[0].scope_id, "agent-1");
        assert!((history[0].cost_usd - 0.05).abs() < 1e-9);
        assert!((history[1].cost_usd - 0.10).abs() < 1e-9);
        assert!(
            history[0].recorded_at <= history[1].recorded_at,
            "ordered by recorded_at ascending"
        );

        let empty = provider
            .list_cost_history("agent", "agent-nonexistent")
            .await
            .expect("list history for unknown scope_id");
        assert!(empty.is_empty());
    }

    #[test]
    fn user_prompt_caching_settings_survive_process_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("user_prompt_caching_reload.db");
        let endpoint = format!("surrealkv://{}", db_path.display());
        let test_name = "uar::persistence::providers::surreal::tests::user_prompt_caching_settings_process_phase";

        for phase in ["save", "load"] {
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", test_name, "--nocapture"])
                .env("UAR_PROMPT_CACHING_TEST_PHASE", phase)
                .env("UAR_PROMPT_CACHING_TEST_ENDPOINT", &endpoint)
                .status()
                .expect("run isolated persistence phase");
            assert!(status.success(), "{phase} child process failed");
        }
    }

    #[tokio::test]
    async fn user_prompt_caching_settings_process_phase() {
        use super::SurrealDbProvider;
        use crate::uar::domain::prompt_caching::UserPromptCachingSettings;
        use crate::uar::persistence::PersistenceLayer;

        let Ok(phase) = std::env::var("UAR_PROMPT_CACHING_TEST_PHASE") else {
            return;
        };
        let endpoint = std::env::var("UAR_PROMPT_CACHING_TEST_ENDPOINT").expect("endpoint");
        let principal_id = "v1:t:8:tenant-a:s:3:sam";
        let provider = SurrealDbProvider::new(&endpoint, None, None, None, None)
            .await
            .expect("connect provider");

        if phase == "save" {
            let mut settings = UserPromptCachingSettings::new(principal_id);
            settings.prompt_caching_enabled = Some(true);
            provider
                .save_user_prompt_caching_settings(&settings)
                .await
                .expect("save user settings");
        } else {
            let loaded = provider
                .load_user_prompt_caching_settings(principal_id)
                .await
                .expect("load user settings")
                .expect("persisted record");
            assert_eq!(loaded.user_id, principal_id);
            assert_eq!(loaded.prompt_caching_enabled, Some(true));
        }
    }
}
