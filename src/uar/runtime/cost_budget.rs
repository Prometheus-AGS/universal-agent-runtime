//! Per-scope cost budgets + spend aggregation (CH-06, fable §R11 / §7).
//!
//! Builds on the existing opt-in cost estimation (`LlmConfig.cost_tracking`,
//! `estimate_cost`, the `uar_llm_cost_usd` metric). This module adds the
//! *accounting* layer the runtime was missing: aggregate spend per run / task /
//! session / agent, declare budget envelopes, and emit threshold-crossing
//! events so the UI and operators can react before a runaway burns the budget.
//!
//! The synchronous tracker measures live activity; the trusted driver wrapper
//! reserves and settles durable aggregate liability before exposing provider events.

use std::collections::{BTreeMap, HashMap, VecDeque};
use crate::llm::task_classifier::{ModeledAttemptRole, ModeledLatencyProfile, RoutingDestination, TaskClass};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::uar::persistence::PersistenceLayer;
use crate::uar::persistence::accounting::{
    AccountingError, CallAdmission, CallIdentity, CallUsage, ScopeBinding, ScopeIdentity,
    ScopeLimits,
};

use crate::uar::api::a2a::contract::{UarUsageGrant, UarUsageReceipt};
use crate::uar::runtime::thread::policy_intersection::ThreadBudgets;

/// The trusted team host allocates this maximum response slice before granting
/// the remaining finite envelope to the request input allowance.
pub(crate) const TEAM_MAX_OUTPUT_TOKENS: u64 = 64_000;

/// Split a trusted team allocation into independently finite input and output
/// allowances without treating either as a measured provider token count.
pub(crate) fn team_token_allocation(total: u64) -> anyhow::Result<(u64, u64)> {
    let output = TEAM_MAX_OUTPUT_TOKENS.min(total / 2);
    let input = total
        .checked_sub(output)
        .ok_or_else(|| anyhow::anyhow!("team token allocation overflows"))?;
    anyhow::ensure!(
        input > 0 && output > 0,
        "team token allocation must leave nonzero input and output allowances"
    );
    Ok((input, output))
}

/// Closed, field-free storage classification for admission diagnostics; never exposes error text.
fn storage_error_kind(error: &anyhow::Error) -> &'static str {
    #[cfg(feature = "surreal-backend")]
    for cause in error.chain() {
        if let Some(storage) = cause.downcast_ref::<surrealdb::Error>() {
            return if matches!(
                storage.query_details(),
                Some(surrealdb::types::QueryError::TransactionConflict)
            ) {
                "transaction_conflict"
            } else {
                "other_storage_error"
            };
        }
    }
    if error.chain().any(|cause| cause.is::<AccountingError>()) {
        "accounting_error"
    } else {
        "non_storage"
    }
}

/// Closed SurrealDB kind/subkind chain; never formats error text or detail fields.
fn storage_error_detail(error: &anyhow::Error) -> String {
    #[cfg(feature = "surreal-backend")]
    for cause in error.chain() {
        if let Some(storage) = cause.downcast_ref::<surrealdb::Error>() {
            use surrealdb::types::{
                ConfigurationError, ErrorDetails, NotFoundError, QueryError, SerializationError,
                ValidationError,
            };
            let label = |storage: &surrealdb::Error| {
                let subtype = match storage.details() {
                    ErrorDetails::Query(Some(QueryError::NotExecuted)) => Some("NotExecuted"),
                    ErrorDetails::Query(Some(QueryError::TimedOut { .. })) => Some("TimedOut"),
                    ErrorDetails::Query(Some(QueryError::Cancelled)) => Some("Cancelled"),
                    ErrorDetails::Query(Some(QueryError::TransactionConflict)) => {
                        Some("TransactionConflict")
                    }
                    ErrorDetails::Validation(Some(ValidationError::Parse)) => Some("Parse"),
                    ErrorDetails::Validation(Some(ValidationError::InvalidRequest)) => {
                        Some("InvalidRequest")
                    }
                    ErrorDetails::Validation(Some(ValidationError::InvalidParams)) => {
                        Some("InvalidParams")
                    }
                    ErrorDetails::Validation(Some(ValidationError::NamespaceEmpty)) => {
                        Some("NamespaceEmpty")
                    }
                    ErrorDetails::Validation(Some(ValidationError::DatabaseEmpty)) => {
                        Some("DatabaseEmpty")
                    }
                    ErrorDetails::Validation(Some(ValidationError::InvalidParameter {
                        ..
                    })) => Some("InvalidParameter"),
                    ErrorDetails::Validation(Some(ValidationError::InvalidContent { .. })) => {
                        Some("InvalidContent")
                    }
                    ErrorDetails::Validation(Some(ValidationError::InvalidMerge { .. })) => {
                        Some("InvalidMerge")
                    }
                    ErrorDetails::Configuration(Some(
                        ConfigurationError::LiveQueryNotSupported,
                    )) => Some("LiveQueryNotSupported"),
                    ErrorDetails::Configuration(Some(ConfigurationError::BadLiveQueryConfig)) => {
                        Some("BadLiveQueryConfig")
                    }
                    ErrorDetails::Configuration(Some(ConfigurationError::BadGraphqlConfig)) => {
                        Some("BadGraphqlConfig")
                    }
                    ErrorDetails::Configuration(Some(ConfigurationError::DialectNotSupported)) => {
                        Some("DialectNotSupported")
                    }
                    ErrorDetails::Serialization(Some(SerializationError::Serialization)) => {
                        Some("Serialization")
                    }
                    ErrorDetails::Serialization(Some(SerializationError::Deserialization)) => {
                        Some("Deserialization")
                    }
                    ErrorDetails::NotFound(Some(NotFoundError::Table { .. })) => Some("Table"),
                    ErrorDetails::NotFound(Some(NotFoundError::Record { .. })) => Some("Record"),
                    ErrorDetails::NotFound(Some(NotFoundError::Namespace { .. })) => {
                        Some("Namespace")
                    }
                    ErrorDetails::NotFound(Some(NotFoundError::Database { .. })) => {
                        Some("Database")
                    }
                    ErrorDetails::NotFound(Some(NotFoundError::Transaction)) => Some("Transaction"),
                    ErrorDetails::Query(None)
                    | ErrorDetails::Validation(None)
                    | ErrorDetails::Configuration(None)
                    | ErrorDetails::Serialization(None)
                    | ErrorDetails::NotFound(None) => Some("Unspecified"),
                    _ => None,
                };
                subtype.map_or_else(
                    || storage.kind_str().to_owned(),
                    |subtype| format!("{}:{subtype}", storage.kind_str()),
                )
            };
            let mut detail = label(storage);
            let mut current = storage;
            while let Some(inner) = current.cause() {
                detail.push_str("<-");
                detail.push_str(&label(inner));
                current = inner;
            }
            return detail;
        }
    }
    let _ = error;
    "none".to_owned()
}

/// Budget-owned failure provenance, independent of provider response content.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub(crate) enum BudgetFailureOrigin {
    #[error("budget_admission_failed")]
    Admission,
    #[error("Model call cancelled with its root run")]
    RootCancellation,
    #[error("Root budget timeout exceeded")]
    RootDeadline,
    #[error("modeled_latency_exceeded: {used_ms} + {estimate_ms} exceeds {ceiling_ms} ms")]
    ModeledExceeded { used_ms: u64, estimate_ms: u64, ceiling_ms: u64 },
    #[error("modeled_latency_accounting_unavailable")]
    ModeledUnavailable,
    #[error("budget_usage_accounting_failed")]
    UsageAccounting,
}

impl BudgetFailureOrigin {
    pub(crate) const fn category(self) -> &'static str {
        match self {
            Self::Admission => "budget_admission_failed",
            Self::RootCancellation => "budget_root_cancelled",
            Self::RootDeadline => "budget_root_deadline_exceeded",
            Self::ModeledExceeded { .. } => "modeled_latency_exceeded",
            Self::ModeledUnavailable => "modeled_latency_accounting_unavailable",
            Self::UsageAccounting => "budget_usage_accounting_failed",
        }
    }
}

/// Closed client-facing `(code, message)` for a budget-owned refusal: the category plus the
/// `AccountingError` cause. Typed provider failures keep their own code; no error text is used.
pub(crate) fn client_failure(error: &anyhow::Error) -> Option<(&'static str, String)> {
    if crate::llm::ProviderError::from_anyhow(error).is_some() {
        return None;
    }
    let origin = error.downcast_ref::<BudgetFailureOrigin>()?;
    let category = origin.category();
    if matches!(origin, BudgetFailureOrigin::ModeledExceeded { .. }) {
        return Some((category, origin.to_string()));
    }
    let message = match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<AccountingError>())
    {
        Some(cause) => format!("{category}: {cause}"),
        None => category.to_owned(),
    };
    Some((category, message))
}

#[derive(Debug, thiserror::Error)]
#[error("Prepared destination ceased to fit before submission")]
pub(crate) struct UnsentDestinationRefusal;

pub(crate) fn mark_unsent_refusal(error: anyhow::Error) -> anyhow::Error {
    if matches!(error.downcast_ref::<BudgetFailureOrigin>(), Some(BudgetFailureOrigin::ModeledExceeded { .. }))
        || matches!(error.downcast_ref::<AccountingError>(), Some(AccountingError::Exhausted))
        || error.downcast_ref::<crate::llm::router::DestinationAdmissionError>().is_some()
    { error.context(UnsentDestinationRefusal) } else { error }
}

/// The dimension a budget / spend record is keyed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum BudgetScope {
    Run,
    Task,
    Session,
    Agent,
    /// Whole-deployment ("house") spend.
    Global,
}

impl BudgetScope {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Task => "task",
            Self::Session => "session",
            Self::Agent => "agent",
            Self::Global => "global",
        }
    }
}

/// A configured budget limit for one `(scope, scope_id)`.
#[derive(Debug, Clone, Copy)]
pub struct BudgetLimit {
    /// Hard ceiling in USD. Spend beyond this reports `Exceeded`.
    pub limit_usd: f64,
    /// Fraction (0.0–1.0) at which a `Warning` fires (e.g. 0.8 = 80%).
    pub warn_at: f64,
}

impl Default for BudgetLimit {
    fn default() -> Self {
        Self {
            limit_usd: f64::INFINITY,
            warn_at: 0.8,
        }
    }
}

/// Result of recording spend against a budget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BudgetStatus {
    /// Under the warning threshold.
    Ok,
    /// At/over `warn_at * limit` but under `limit`.
    Warning { spent_usd: f64, limit_usd: f64 },
    /// At/over the hard limit.
    Exceeded { spent_usd: f64, limit_usd: f64 },
}

impl BudgetStatus {
    #[must_use]
    pub fn is_exceeded(self) -> bool {
        matches!(self, Self::Exceeded { .. })
    }
}

#[derive(Debug, Default)]
struct Inner {
    modeled: HashMap<String, ModeledLedger>,
    /// (scope, scope_id) -> accumulated USD spend.
    spend: HashMap<(BudgetScope, String), f64>,
    /// (scope, scope_id) -> configured limit.
    limits: HashMap<(BudgetScope, String), BudgetLimit>,
    tokens: HashMap<(BudgetScope, String), u64>,
    runs: HashMap<String, RunUsage>,
    remote_reservations: HashMap<String, RemoteReservationState>,
    // Host identities for non-additive breakdowns of the shared root ledger.
    graph_dispatch: HashMap<String, GraphDispatch>,
    contributors: BTreeMap<(String, String), &'static str>,
    released_remote: BTreeMap<(String, String), serde_json::Value>,
    accounting_owners: HashMap<String, String>,
}

#[derive(Debug)]
struct GraphDispatch {
    limits: ThreadBudgets,
    stopped: bool,
}

#[derive(Debug, Clone)]
struct RemoteReservationState {
    scopes: Vec<(BudgetScope, String)>,
    usage_id: String,
    grant: UarUsageGrant,
    used: UarUsageReceipt,
    child_thread_id: Option<String>,
    received_usage: bool,
    submitted_messages: u64,
    deadline: Option<Instant>,
}

/// Source-owned lease for one governed remote child. Dropping this handle does
/// not release capacity: the host must prove no dispatch occurred or obtain
/// confirmed terminal cleanup before releasing it.
#[derive(Debug, Clone)]
pub(crate) struct RemoteBudgetReservation {
    tracker: CostBudgetTracker,
    id: String,
    grant: UarUsageGrant,
    released: Arc<std::sync::atomic::AtomicBool>,
    durable: Option<DurableCall>,
    unresolved: Arc<std::sync::atomic::AtomicBool>,
}

/// One host-owned SendMessage payload. The complete JSON command is the only
/// frame. Headers and opening a connection do not constitute a submission.
#[derive(Clone, Debug)]
pub(crate) struct RemoteSendGate {
    reservation: RemoteBudgetReservation,
    cancellation: tokio_util::sync::CancellationToken,
    disposition: Arc<std::sync::atomic::AtomicU8>,
}

impl RemoteSendGate {
    pub(crate) fn payload(&self, bytes: Vec<u8>) -> std::io::Result<Vec<u8>> {
        let mut inner = self.reservation.tracker.inner.lock()
            .map_err(|_| std::io::Error::other("remote admission unavailable"))?;
        let lease = inner.remote_reservations.get(&self.reservation.id)
            .ok_or_else(|| std::io::Error::other("remote reservation closed"))?;
        let now = Instant::now();
        if self.cancellation.is_cancelled() || lease.deadline.is_some_and(|deadline| now >= deadline) {
            return Err(std::io::Error::other("remote send stopped"));
        }
        if let Some(graph) = inner.graph_dispatch.get(&lease.usage_id) {
            // The peer already owns the offer. Test actual economic balances,
            // including usage since reservation, without charging its grant.
            let exhausted = CostBudgetTracker::check_scope_limits(&inner, &lease.scopes, &graph.limits, false).is_err()
                || graph.limits.rate_limit.as_ref().is_some_and(|rate| {
                    let window = |entries: &VecDeque<(Instant, u64)>| entries.iter()
                        .filter(|(at, _)| now.duration_since(*at) < Duration::from_secs(60))
                        .fold(0_u64, |total, (_, count)| total.saturating_add(*count));
                    let activity = inner.runs.get(&lease.usage_id);
                    let (requests, tokens) = inner.remote_reservations.values()
                        .filter(|other| other.usage_id == lease.usage_id)
                        .fold((activity.map_or(0, |u| window(&u.requests)), activity.map_or(0, |u| window(&u.token_window))),
                            |(requests, tokens), other| (requests.saturating_add(other.used.model_requests),
                                tokens.saturating_add(other.used.total_tokens)));
                    rate.requests_per_minute.is_some_and(|limit| requests >= u64::from(limit))
                        || rate.tokens_per_minute.is_some_and(|limit| tokens >= limit)
                });
            if graph.stopped || exhausted {
                let id = lease.usage_id.clone();
                if let Some(graph) = inner.graph_dispatch.get_mut(&id) { graph.stopped = true; }
                return Err(std::io::Error::other("graph dispatch stopped"));
            }
        }
        self.disposition.compare_exchange(0, 1, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire)
            .map_err(|_| std::io::Error::other("remote send already submitted or withdrawn"))?;
        let lease = inner.remote_reservations.get_mut(&self.reservation.id)
            .ok_or_else(|| std::io::Error::other("remote reservation closed"))?;
        lease.submitted_messages = lease.submitted_messages.saturating_add(1);
        Ok(bytes)
    }

    /// Winning this CAS proves neither this nor a later poll can submit bytes.
    pub(crate) fn withdraw_unsent(&self) -> bool {
        self.disposition.compare_exchange(0, 2, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire)
            .map_or_else(|state| state == 2, |_| true)
    }
}

#[derive(Debug, Default)]
struct RunUsage {
    usage_reports: u64,
    completed_usage_reports: u64,
    unpriced_usage: bool,
    total_tokens: u64,
    cost_usd: f64,
    tool_calls: u64,
    total_requests: u64,
    opened_requests: u64,
    requests: VecDeque<(Instant, u64)>,
    token_window: VecDeque<(Instant, u64)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RunUsageSnapshot {
    pub(crate) usage_reports: u64,
    pub(crate) completed_usage_reports: u64,
    pub(crate) unpriced_usage: bool,
    pub(crate) total_tokens: u64,
    pub(crate) cost_usd: f64,
    pub(crate) model_requests: u64,
    pub(crate) tool_calls: u64,
}

/// Immutable local-accounting evidence retained across a caller-tool handoff.
/// Durable monetary liabilities remain in the existing accounting store.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientToolBudgetSnapshot {
    version: u32,
    owner: String,
    source_usage_id: String,
    captured_at_ms: i64,
    elapsed_root_ms: u64,
    deadline_at_ms: Option<i64>,
    limits: ThreadBudgets,
    scopes: Vec<ClientToolScopeSnapshot>,
    activity: ClientToolActivitySnapshot,
    remote: Option<ClientToolRemoteSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modeled: Option<ModeledLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    classification: Option<RoutingClassification>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RoutingClassification {
    revision: String,
    connection_fingerprint: String,
    class: TaskClass,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ModeledLedger {
    version: u32,
    scope: String,
    #[serde(default)]
    writer_run: String,
    #[serde(default)]
    sealed: bool,
    profile_sha256: String,
    ceiling_ms: u64,
    attempts: BTreeMap<String, ModeledCharge>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ModeledCharge {
    model: String,
    connection_fingerprint: String,
    role: ModeledAttemptRole,
    original_role: ModeledAttemptRole,
    milliseconds: u64,
    disposition: ModeledDisposition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum ModeledDisposition { Reserved, Unresolved, Submitted, SubmittedUnresolved, Settled }

impl ModeledLedger {
    fn check(&self, estimate_ms: u64) -> anyhow::Result<()> {
        let used_ms = self.attempts.values().try_fold(0_u64, |total, row| total.checked_add(row.milliseconds))
            .ok_or(BudgetFailureOrigin::ModeledUnavailable)?;
        if used_ms.checked_add(estimate_ms).is_none_or(|total| total > self.ceiling_ms) {
            return Err(BudgetFailureOrigin::ModeledExceeded { used_ms, estimate_ms, ceiling_ms: self.ceiling_ms }.into());
        }
        Ok(())
    }
}

// Until the driver's send future is polled, cancellation or a failed durable
// reservation proves that there was no submission. After polling, retain the
// liability even if the transport cannot report how far it got.
struct ModeledReservation {
    tracker: CostBudgetTracker,
    scope: String,
    id: String,
    opening_polled: bool,
    submission: Arc<std::sync::atomic::AtomicU8>,
}

impl ModeledReservation {
    fn record(&self, disposition: ModeledDisposition) {
        if let Ok(mut inner) = self.tracker.inner.lock()
            && let Some(charge) = inner.modeled.get_mut(&self.scope).and_then(|row| row.attempts.get_mut(&self.id)) {
            charge.disposition = charge.disposition.max(disposition);
        }
    }
}

impl Drop for ModeledReservation {
    fn drop(&mut self) {
        let submission = self.submission.load(std::sync::atomic::Ordering::Acquire);
        if !self.opening_polled || submission == 1 {
            if let Ok(mut inner) = self.tracker.inner.lock() && let Some(ledger) = inner.modeled.get_mut(&self.scope) {
                ledger.attempts.remove(&self.id);
            }
        } else {
            self.record(if submission == 2 { ModeledDisposition::SubmittedUnresolved } else { ModeledDisposition::Unresolved });
        }
    }
}

tokio::task_local! { static MODELED_SUBMISSION: Arc<std::sync::atomic::AtomicU8>; }

pub(crate) fn observe_modeled_submission(submitted: bool) {
    let _ = MODELED_SUBMISSION.try_with(|state| {
        state.fetch_max(if submitted { 2 } else { 1 }, std::sync::atomic::Ordering::AcqRel);
    });
}

tokio::task_local! { static MODEL_RETRY: bool; }
tokio::task_local! { static BOUNDED_IMAGE_RESERVATION: BoundedImageReservation; }

#[derive(Clone, Copy, Debug)]
pub(crate) struct BoundedImageReservation {
    pub(crate) wire_sha256: [u8; 32],
    pub(crate) call_identity_sha256: [u8; 32],
    pub(crate) reserved_tokens: u64,
    pub(crate) revision: u64,
}

pub(crate) fn bounded_image_reservation() -> Option<BoundedImageReservation> {
    BOUNDED_IMAGE_RESERVATION.try_with(|reservation| *reservation).ok()
}

pub(crate) async fn with_model_retry<T>(retry: bool, future: impl std::future::Future<Output = T>) -> T {
    MODEL_RETRY.scope(retry, future).await
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct ClientToolScopeSnapshot {
    scope: BudgetScope,
    id: String,
    tokens: u64,
    cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct ClientToolActivitySnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opened_requests: Option<u64>,
    cumulative: RunUsageSnapshot,
    requests: Vec<(i64, u64)>,
    tokens: Vec<(i64, u64)>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct ClientToolRemoteSnapshot {
    accounting_id: String,
    elapsed_ms: u64,
    activity: ClientToolActivitySnapshot,
}

fn handoff_activity(
    usage: Option<&RunUsage>,
    now: Instant,
    wall_ms: i64,
) -> anyhow::Result<ClientToolActivitySnapshot> {
    let windows = |entries: Option<&VecDeque<(Instant, u64)>>| -> anyhow::Result<Vec<(i64, u64)>> {
        entries
            .into_iter()
            .flatten()
            .filter(|(at, _)| now.saturating_duration_since(*at) < Duration::from_secs(60))
            .map(|(at, count)| {
                let age = i64::try_from(now.saturating_duration_since(*at).as_millis())?;
                Ok((
                    wall_ms
                        .checked_sub(age)
                        .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?,
                    *count,
                ))
            })
            .collect()
    };
    Ok(ClientToolActivitySnapshot {
        opened_requests: Some(usage.map_or(0, |usage| usage.opened_requests)),
        cumulative: RunUsageSnapshot {
            usage_reports: usage.map_or(0, |v| v.usage_reports),
            completed_usage_reports: usage.map_or(0, |v| v.completed_usage_reports),
            unpriced_usage: usage.is_some_and(|v| v.unpriced_usage),
            total_tokens: usage.map_or(0, |v| v.total_tokens),
            cost_usd: usage.map_or(0.0, |v| v.cost_usd),
            model_requests: usage.map_or(0, |v| v.total_requests),
            tool_calls: usage.map_or(0, |v| v.tool_calls),
        },
        requests: windows(usage.map(|v| &v.requests))?,
        tokens: windows(usage.map(|v| &v.token_window))?,
    })
}

fn restore_handoff_activity(
    usage: &mut RunUsage,
    saved: &ClientToolActivitySnapshot,
    now: Instant,
    wall_ms: i64,
) -> anyhow::Result<()> {
    let total = &saved.cumulative;
    anyhow::ensure!(
        total.cost_usd.is_finite() && total.cost_usd >= 0.0,
        "invalid_client_budget_usage"
    );
    usage.usage_reports = usage.usage_reports.max(total.usage_reports);
    usage.completed_usage_reports = usage
        .completed_usage_reports
        .max(total.completed_usage_reports);
    usage.unpriced_usage |= total.unpriced_usage;
    usage.total_tokens = usage.total_tokens.max(total.total_tokens);
    usage.cost_usd = usage.cost_usd.max(total.cost_usd);
    usage.total_requests = usage.total_requests.max(total.model_requests);
    let opened = saved.opened_requests.unwrap_or(total.usage_reports);
    anyhow::ensure!(opened <= total.model_requests, "invalid_client_budget_usage");
    usage.opened_requests = usage.opened_requests.max(opened);
    usage.tool_calls = usage.tool_calls.max(total.tool_calls);
    // Per-wall-second maxima make repeated restoration idempotent and preserve
    // already observed activity without charging a usage delta a second time.
    let merge =
        |current: &mut VecDeque<(Instant, u64)>, entries: &[(i64, u64)]| -> anyhow::Result<()> {
            let mut buckets = std::collections::BTreeMap::<i64, u64>::new();
            for (at, count) in current.iter() {
                let age = i64::try_from(now.saturating_duration_since(*at).as_millis())?;
                let timestamp = wall_ms
                    .checked_sub(age)
                    .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?;
                let bucket = buckets.entry(timestamp.div_euclid(1000)).or_default();
                *bucket = bucket.saturating_add(*count);
            }
            let mut saved_buckets = std::collections::BTreeMap::<i64, u64>::new();
            for (timestamp, count) in entries {
                anyhow::ensure!(*timestamp <= wall_ms, "client_budget_clock_reversed");
                let bucket = saved_buckets.entry(timestamp.div_euclid(1000)).or_default();
                *bucket = bucket.saturating_add(*count);
            }
            for (second, count) in saved_buckets {
                let bucket = buckets.entry(second).or_default();
                *bucket = (*bucket).max(count);
            }
            let mut merged = VecDeque::new();
            for (second, count) in buckets {
                // Use the end of the bucket: rounding may extend the restriction
                // by under a second, but cannot expire observed spend early.
                let timestamp = second
                    .checked_mul(1000)
                    .and_then(|v| v.checked_add(999))
                    .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?
                    .min(wall_ms);
                let age = u64::try_from(wall_ms - timestamp)?;
                if age < 60_000 {
                    merged.push_back((
                        now.checked_sub(Duration::from_millis(age))
                            .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?,
                        count,
                    ));
                }
            }
            *current = merged;
            Ok(())
        };
    merge(&mut usage.requests, &saved.requests)?;
    merge(&mut usage.token_window, &saved.tokens)?;
    Ok(())
}

/// Target-local binding for the cumulative capacity leased by a source UAR.
/// The start instant is fixed when the governed actor is created so follow-up
/// turns cannot reset the lease timeout.
#[derive(Debug, Clone)]
pub(crate) struct RemoteUsageGrantBinding {
    pub(crate) accounting_id: String,
    pub(crate) grant: UarUsageGrant,
    pub(crate) started_at: Instant,
}

impl RunUsage {
    fn prune(&mut self, now: Instant) {
        let minute = Duration::from_secs(60);
        while self
            .requests
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= minute)
        {
            self.requests.pop_front();
        }
        while self
            .token_window
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= minute)
        {
            self.token_window.pop_front();
        }
    }
}

/// Thread-safe cost-budget tracker. Cloneable handle over shared state.
#[derive(Debug, Clone, Default)]
pub struct CostBudgetTracker {
    // No I/O or awaits while held. Synchronous updates let a received usage
    // event charge every scope before a caller can cancel its stream future.
    inner: Arc<Mutex<Inner>>,
}

impl CostBudgetTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn run_usage(&self, run_id: &str) -> RunUsageSnapshot {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::usage_snapshot(&inner, run_id)
    }

    pub(crate) fn acknowledge_cancel(&self, run_id: &str, token: &tokio_util::sync::CancellationToken) {
        let mut inner = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(graph) = inner.graph_dispatch.get_mut(run_id) {
            graph.stopped = true;
        }
        token.cancel();
    }

    pub(crate) fn graph_usage(&self, run_id: &str) -> (serde_json::Value, bool) {
        let inner = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut peer_requests = 0_u64;
        let contributors = inner.contributors.iter()
            .filter(|((root, _), _)| root == run_id)
            .map(|((_, id), kind)| {
                let observed = Self::usage_snapshot(&inner, id);
                if *kind == "remote_thread" {
                    peer_requests = peer_requests.saturating_add(observed.model_requests);
                }
                serde_json::json!({ "scope": kind, "id": id, "observed": Self::graph_observation(observed) })
            }).collect::<Vec<_>>();
        let mut held = BTreeMap::new();
        for (id, lease) in &inner.remote_reservations {
            if lease.usage_id == run_id {
                held.insert(id, serde_json::json!({
                    "child_thread_id": lease.child_thread_id, "grant": lease.grant,
                    "submitted_messages": lease.submitted_messages,
                    "observed": lease.received_usage.then_some(&lease.used), "disposition": "unresolved",
                }));
            }
        }
        let released: BTreeMap<_, _> = inner.released_remote.iter()
            .filter(|((root, _), _)| root == run_id)
            .map(|((_, reservation), evidence)| (reservation, evidence))
            .collect();
        let inclusive = Self::usage_snapshot(&inner, run_id);
        let unconfirmed = inclusive.model_requests.saturating_sub(peer_requests)
            .saturating_sub(inclusive.completed_usage_reports);
        let unresolved = !held.is_empty();
        let receipt = serde_json::json!({
            "local_model_attempts_without_settled_usage": unconfirmed,
            "released_remote_reservations": released,
            "run_id": run_id, "inclusive": Self::graph_observation(inclusive),
            "included_children": contributors, "held_remote_reservations": held,
        });
        (receipt, unresolved)
    }

    fn graph_observation(usage: RunUsageSnapshot) -> serde_json::Value {
        serde_json::json!({
            "provider_openings_or_peer_requests": usage.model_requests,
            "admitted_tool_attempts": usage.tool_calls,
            "total_tokens": usage.total_tokens, "cost_usd": usage.cost_usd,
            "usage_reports": usage.usage_reports, "completed_usage_reports": usage.completed_usage_reports,
            "unpriced_usage": usage.unpriced_usage,
        })
    }

    fn usage_snapshot(inner: &Inner, run_id: &str) -> RunUsageSnapshot {
        let activity = inner.runs.get(run_id);
        RunUsageSnapshot {
            usage_reports: activity.map_or(0, |usage| usage.usage_reports),
            completed_usage_reports: activity.map_or(0, |usage| usage.completed_usage_reports),
            unpriced_usage: activity.is_some_and(|usage| usage.unpriced_usage),
            total_tokens: activity.map_or(0, |usage| usage.total_tokens),
            cost_usd: activity.map_or(0.0, |usage| usage.cost_usd),
            model_requests: activity.map_or(0, |usage| usage.opened_requests),
            tool_calls: activity.map_or(0, |usage| usage.tool_calls),
        }
    }

    /// Set (or replace) the budget limit for a `(scope, scope_id)`.
    pub async fn set_limit(&self, scope: BudgetScope, scope_id: &str, limit: BudgetLimit) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .limits
            .insert((scope, scope_id.to_string()), limit);
    }

    /// Record `cost_usd` of spend against a `(scope, scope_id)` and return the
    /// resulting status. Emits a `cost.budget.*` tracing event on threshold
    /// crossings so downstream (UI/alerts) can react; also updates the
    /// `uar_cost_budget_spent_usd` gauge.
    pub async fn record(&self, scope: BudgetScope, scope_id: &str, cost_usd: f64) -> BudgetStatus {
        let key = (scope, scope_id.to_string());
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let spent = {
            let e = guard.spend.entry(key.clone()).or_insert(0.0);
            *e += cost_usd.max(0.0);
            *e
        };
        let limit = guard.limits.get(&key).copied().unwrap_or_default();
        drop(guard);

        #[cfg(feature = "telemetry")]
        metrics::gauge!(
            "uar_cost_budget_spent_usd",
            "scope" => scope.as_str(),
        )
        .set(spent);

        let status = if spent >= limit.limit_usd {
            tracing::warn!(
                name: "cost.budget.exceeded",
                scope = scope.as_str(), scope_id, spent_usd = spent, limit_usd = limit.limit_usd,
                "cost budget exceeded"
            );
            BudgetStatus::Exceeded {
                spent_usd: spent,
                limit_usd: limit.limit_usd,
            }
        } else if limit.limit_usd.is_finite() && spent >= limit.warn_at * limit.limit_usd {
            tracing::warn!(
                name: "cost.budget.warning",
                scope = scope.as_str(), scope_id, spent_usd = spent, limit_usd = limit.limit_usd,
                "cost budget warning threshold crossed"
            );
            BudgetStatus::Warning {
                spent_usd: spent,
                limit_usd: limit.limit_usd,
            }
        } else {
            BudgetStatus::Ok
        };
        status
    }

    /// Current accumulated spend for a `(scope, scope_id)`.
    pub async fn spent(&self, scope: BudgetScope, scope_id: &str) -> f64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spend
            .get(&(scope, scope_id.to_string()))
            .copied()
            .unwrap_or(0.0)
    }

    /// Inspect a scope without charging it again at run completion.
    pub async fn status(&self, scope: BudgetScope, scope_id: &str) -> BudgetStatus {
        let key = (scope, scope_id.to_string());
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        budget_status(
            inner.spend.get(&key).copied().unwrap_or(0.0),
            inner.limits.get(&key).copied().unwrap_or_default(),
        )
    }

    fn check_limits(
        inner: &Inner,
        scopes: &[(BudgetScope, String)],
        limits: &ThreadBudgets,
    ) -> anyhow::Result<()> {
        Self::check_scope_limits(inner, scopes, limits, true)
    }

    fn check_graph_limits(inner: &mut Inner, scopes: &[(BudgetScope, String)], id: &str, limits: &ThreadBudgets) -> anyhow::Result<()> {
        if inner.graph_dispatch.get(id).is_some_and(|graph| graph.stopped) {
            return Err(BudgetFailureOrigin::Admission.into());
        }
        let admission = Self::check_limits(inner, scopes, limits);
        if admission.is_err() && inner.graph_dispatch.get(id).is_some_and(|graph|
            Self::check_scope_limits(inner, scopes, &graph.limits, false).is_err()) {
            if let Some(graph) = inner.graph_dispatch.get_mut(id) { graph.stopped = true; }
        }
        admission
    }

    fn check_scope_limits(inner: &Inner, scopes: &[(BudgetScope, String)], limits: &ThreadBudgets, include_reserved: bool) -> anyhow::Result<()> {
        for key in scopes {
            let (reserved_tokens, reserved_cost) = if include_reserved { reserved_scope(inner, key) } else { (0, 0.0) };
            let spent = inner.spend.get(key).copied().unwrap_or(0.0) + reserved_cost;
            let limit = inner.limits.get(key).copied().unwrap_or_default();
            if budget_status(spent, limit).is_exceeded() {
                anyhow::bail!("{} cost budget exceeded", key.0.as_str());
            }
            let token_limit = match key.0 {
                BudgetScope::Run => limits.max_tokens_per_turn,
                BudgetScope::Session => limits.max_tokens_per_session,
                _ => None,
            };
            if token_limit.is_some_and(|limit| {
                inner
                    .tokens
                    .get(key)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(reserved_tokens)
                    >= limit
            }) {
                anyhow::bail!("{} token budget exceeded", key.0.as_str());
            }
            if key.0 == BudgetScope::Session
                && limits
                    .max_cost_per_session_usd
                    .is_some_and(|limit| spent >= limit)
            {
                anyhow::bail!("Session cost budget exceeded");
            }
        }
        Ok(())
    }

    fn admit(
        &self,
        scopes: &[(BudgetScope, String)],
        usage_id: &str,
        executing_child: Option<&str>,
        limits: &ThreadBudgets,
        model: Option<&str>,
        remote: Option<&RemoteUsageGrantBinding>,
    ) -> anyhow::Result<()> {
        // A poisoned ledger cannot authorize more paid work. No await may
        // separate checking shared counters from reserving a model attempt.
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        Self::check_graph_limits(&mut inner, scopes, usage_id, limits)?;
        check_remote_grant(&inner, remote, model.is_some(), false, 0, 0.0)?;
        if let Some(model) = model {
            let finite_cost_limit = limits.max_cost_per_session_usd.is_some()
                || scopes.iter().any(|key| {
                    inner
                        .limits
                        .get(key)
                        .is_some_and(|limit| limit.limit_usd.is_finite())
                });
            if finite_cost_limit && crate::llm::catalog::estimate_cost(model, 0, 0, 0).is_none() {
                anyhow::bail!("Model has no catalog price for enforcing the active cost budget");
            }
            let now = Instant::now();
            let rate_usage_id = remote.map_or(usage_id, |remote| remote.accounting_id.as_str());
            let (reserved_requests, reserved_rate_tokens, _) =
                reserved_activity(&inner, rate_usage_id);
            let rate_usage = inner.runs.entry(rate_usage_id.to_owned()).or_default();
            rate_usage.prune(now);
            if let Some(rate) = &limits.rate_limit {
                let requests = rate_usage.requests.iter()
                    .fold(0_u64, |sum, (_, count)| sum.saturating_add(*count)).saturating_add(reserved_requests);
                let tokens = rate_usage.token_window.iter()
                    .fold(0_u64, |sum, (_, count)| sum.saturating_add(*count)).saturating_add(reserved_rate_tokens);
                let denied_requests = rate.requests_per_minute.is_some_and(|limit| requests >= u64::from(limit));
                let denied_tokens = rate.tokens_per_minute.is_some_and(|limit| tokens >= limit);
                if denied_requests || denied_tokens {
                    if let Some(graph) = inner.graph_dispatch.get_mut(usage_id)
                        && let Some(root) = &graph.limits.rate_limit {
                        graph.stopped |= root.requests_per_minute.is_some_and(|limit| requests.saturating_sub(reserved_requests) >= u64::from(limit))
                            || root.tokens_per_minute.is_some_and(|limit| tokens.saturating_sub(reserved_rate_tokens) >= limit);
                    }
                    anyhow::bail!(if denied_requests { "Root model request rate exceeded" } else { "Root model token rate exceeded" });
                }
            }
            if let Some(child) = executing_child {
                let usage = inner.runs.entry(child.to_owned()).or_default();
                usage.total_requests = usage.total_requests.saturating_add(1);
            }
            if let Some(remote) = remote {
                let usage = inner.runs.entry(usage_id.to_owned()).or_default();
                usage.total_requests = usage.total_requests.saturating_add(1);
                let usage = inner.runs.entry(remote.accounting_id.clone()).or_default();
                usage.total_requests = usage.total_requests.saturating_add(1);
                usage.requests.push_back((now, 1));
            } else {
                let usage = inner.runs.entry(usage_id.to_owned()).or_default();
                usage.total_requests = usage.total_requests.saturating_add(1);
                usage.requests.push_back((now, 1));
            }
        }
        Ok(())
    }

    fn admit_tool(
        &self,
        scopes: &[(BudgetScope, String)],
        usage_id: &str,
        executing_child: Option<&str>,
        limits: &ThreadBudgets,
        remote: Option<&RemoteUsageGrantBinding>,
    ) -> anyhow::Result<()> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        Self::check_graph_limits(&mut inner, scopes, usage_id, limits)?;
        check_remote_grant(&inner, remote, false, true, 0, 0.0)?;
        let (_, _, reserved_tools) = reserved_activity(&inner, usage_id);
        let usage = inner.runs.entry(usage_id.to_owned()).or_default();
        if limits.max_tool_calls_per_turn.is_some_and(|limit| {
            usage.tool_calls.saturating_add(reserved_tools) >= u64::from(limit)
        }) {
            let committed = usage.tool_calls;
            if let Some(graph) = inner.graph_dispatch.get_mut(usage_id)
                && graph.limits.max_tool_calls_per_turn.is_some_and(|limit| committed >= u64::from(limit)) {
                graph.stopped = true;
            }
            anyhow::bail!("Root tool-call budget exceeded");
        }
        // Count authorized attempts even if execution subsequently fails. A
        // failed tool must not open an unlimited retry allowance.
        usage.tool_calls = usage.tool_calls.saturating_add(1);
        if let Some(child) = executing_child {
            let usage = inner.runs.entry(child.to_owned()).or_default();
            usage.tool_calls = usage.tool_calls.saturating_add(1);
        }
        if let Some(remote) = remote {
            let usage = inner.runs.entry(remote.accounting_id.clone()).or_default();
            usage.tool_calls = usage.tool_calls.saturating_add(1);
        }
        Ok(())
    }

    fn record_usage_report(
        &self,
        usage_id: &str,
        executing_child: Option<&str>,
        remote: Option<&RemoteUsageGrantBinding>,
        priced: bool,
        completed: bool,
    ) -> anyhow::Result<()> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        for id in
            std::iter::once(usage_id).chain(executing_child).chain(remote.map(|remote| remote.accounting_id.as_str()))
        {
            let usage = inner.runs.entry(id.to_owned()).or_default();
            if completed {
                usage.completed_usage_reports = usage.completed_usage_reports.saturating_add(1);
            } else {
                usage.usage_reports = usage.usage_reports.saturating_add(1);
            }
            usage.unpriced_usage |= !priced;
        }
        Ok(())
    }

    fn record_call(
        &self,
        scopes: &[(BudgetScope, String)],
        usage_id: &str,
        executing_child: Option<&str>,
        remote: Option<&RemoteUsageGrantBinding>,
        cost: f64,
        tokens: u64,
    ) -> anyhow::Result<()> {
        let updates = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
            let remote_status = check_remote_grant(&inner, remote, false, false, tokens, cost)
                .map_err(|_| {
                    if let Some(remote) = remote {
                        let usage = inner.runs.get(&remote.accounting_id);
                        let observed_tokens = usage.map_or(0, |usage| usage.total_tokens);
                        let observed_cost = usage.map_or(0.0, |usage| usage.cost_usd);
                        tracing::warn!(
                            name: "cost.remote_grant.rejected",
                            observed_tokens,
                            additional_tokens = tokens,
                            projected_tokens = observed_tokens.saturating_add(tokens),
                            max_total_tokens = ?remote.grant.max_total_tokens,
                            observed_cost_usd = observed_cost,
                            additional_cost_usd = cost,
                            projected_cost_usd = observed_cost + cost,
                            max_total_cost_usd = ?remote.grant.max_total_cost_usd,
                            model_requests = usage.map_or(0, |usage| usage.total_requests),
                            max_total_model_requests = ?remote.grant.max_total_model_requests,
                            tool_calls = usage.map_or(0, |usage| usage.tool_calls),
                            max_total_tool_calls = ?remote.grant.max_total_tool_calls,
                            elapsed_seconds = remote.started_at.elapsed().as_secs(),
                            expires_after_seconds = ?remote.grant.expires_after_seconds,
                            "Host cumulative usage grant rejected model usage"
                        );
                    }
                    anyhow::Error::new(crate::llm::provider_error::ProviderError::new(
                        None,
                        crate::llm::provider_error::ProviderErrorKind::BudgetExceeded,
                        None,
                        "Host cumulative usage grant rejected model usage",
                    ))
                });
            let activity = inner.runs.entry(usage_id.to_owned()).or_default();
            activity.total_tokens = activity.total_tokens.saturating_add(tokens);
            activity.cost_usd = (activity.cost_usd + cost).max(0.0);
            if let Some(child) = executing_child {
                let usage = inner.runs.entry(child.to_owned()).or_default();
                usage.total_tokens = usage.total_tokens.saturating_add(tokens);
                usage.cost_usd = (usage.cost_usd + cost).max(0.0);
            }
            if tokens > 0 && remote.is_none() {
                let now = Instant::now();
                let usage = inner.runs.entry(usage_id.to_owned()).or_default();
                usage.prune(now);
                usage.token_window.push_back((now, tokens));
            }
            if let Some(remote) = remote {
                let usage = inner.runs.entry(remote.accounting_id.clone()).or_default();
                usage.total_tokens = usage.total_tokens.saturating_add(tokens);
                usage.cost_usd = (usage.cost_usd + cost).max(0.0);
                if tokens > 0 {
                    let now = Instant::now();
                    usage.prune(now);
                    usage.token_window.push_back((now, tokens));
                }
            }
            let updates = scopes
                .iter()
                .map(|key| {
                    let total_tokens = inner.tokens.entry(key.clone()).or_default();
                    *total_tokens = total_tokens.saturating_add(tokens);
                    let spent = inner.spend.entry(key.clone()).or_default();
                    *spent = (*spent + cost).max(0.0);
                    let spent = *spent;
                    let limit = inner.limits.get(key).copied().unwrap_or_default();
                    (key, spent, budget_status(spent, limit))
                })
                .collect::<Vec<_>>();
            (updates, remote_status)
        };
        for ((scope, scope_id), spent, status) in updates.0 {
            #[cfg(feature = "telemetry")]
            metrics::gauge!("uar_cost_budget_spent_usd", "scope" => scope.as_str()).set(spent);
            if let BudgetStatus::Warning { limit_usd, .. }
            | BudgetStatus::Exceeded { limit_usd, .. } = status
            {
                tracing::warn!(
                    scope = scope.as_str(),
                    scope_id,
                    spent_usd = spent,
                    limit_usd,
                    exceeded = status.is_exceeded(),
                    "Model call reached a cost budget threshold"
                );
            }
        }
        updates.1
    }
}

fn check_remote_grant(
    inner: &Inner,
    remote: Option<&RemoteUsageGrantBinding>,
    model_attempt: bool,
    tool_attempt: bool,
    additional_tokens: u64,
    additional_cost: f64,
) -> anyhow::Result<()> {
    let Some(remote) = remote else {
        return Ok(());
    };
    remote.grant.validate()?;
    if let Some(seconds) = remote.grant.expires_after_seconds {
        let deadline = remote
            .started_at
            .checked_add(Duration::from_secs(seconds))
            .ok_or_else(|| {
                anyhow::anyhow!("Remote usage grant timeout exceeds the runtime clock range")
            })?;
        anyhow::ensure!(Instant::now() < deadline, "Remote usage grant expired");
    }
    let usage = inner.runs.get(&remote.accounting_id);
    let tokens = usage.map_or(0, |usage| usage.total_tokens);
    let cost = usage.map_or(0.0, |usage| usage.cost_usd);
    let requests = usage.map_or(0, |usage| usage.total_requests);
    let tools = usage.map_or(0, |usage| usage.tool_calls);
    if let Some(limit) = remote.grant.max_total_tokens {
        anyhow::ensure!(
            tokens.saturating_add(additional_tokens) <= limit,
            "Remote cumulative token grant exceeded"
        );
        if model_attempt {
            anyhow::ensure!(tokens < limit, "Remote cumulative token grant exhausted");
        }
    }
    if let Some(limit) = remote.grant.max_total_cost_usd {
        anyhow::ensure!(
            cost + additional_cost <= limit + f64::EPSILON,
            "Remote cumulative cost grant exceeded"
        );
        if model_attempt {
            anyhow::ensure!(cost < limit, "Remote cumulative cost grant exhausted");
        }
    }
    if let Some(limit) = remote.grant.max_total_model_requests {
        anyhow::ensure!(
            requests.saturating_add(u64::from(model_attempt)) <= limit,
            "Remote cumulative model-request grant exceeded"
        );
    }
    if let Some(limit) = remote.grant.max_total_tool_calls {
        anyhow::ensure!(
            tools.saturating_add(u64::from(tool_attempt)) <= limit,
            "Remote cumulative tool-call grant exceeded"
        );
    }
    Ok(())
}

fn reserved_scope(inner: &Inner, key: &(BudgetScope, String)) -> (u64, f64) {
    inner
        .remote_reservations
        .values()
        .filter(|reservation| reservation.scopes.contains(key))
        .fold((0_u64, 0.0_f64), |(tokens, cost), reservation| {
            (
                tokens.saturating_add(
                    reservation
                        .grant
                        .max_total_tokens
                        .unwrap_or(0)
                        .saturating_sub(reservation.used.total_tokens),
                ),
                cost + (reservation.grant.max_total_cost_usd.unwrap_or(0.0)
                    - reservation.used.cost_usd)
                    .max(0.0),
            )
        })
}

fn reserved_activity(inner: &Inner, usage_id: &str) -> (u64, u64, u64) {
    inner
        .remote_reservations
        .values()
        .filter(|reservation| reservation.usage_id == usage_id)
        .fold(
            (0_u64, 0_u64, 0_u64),
            |(requests, tokens, tools), reservation| {
                (
                    requests
                        .saturating_add(reservation.grant.max_total_model_requests.unwrap_or(0)),
                    tokens.saturating_add(reservation.grant.max_total_tokens.unwrap_or(0)),
                    tools.saturating_add(
                        reservation
                            .grant
                            .max_total_tool_calls
                            .unwrap_or(0)
                            .saturating_sub(reservation.used.tool_calls),
                    ),
                )
            },
        )
}

fn lower_remaining(current: Option<u64>, used: u64, reserved: u64) -> Option<u64> {
    current.map(|limit| limit.saturating_sub(used.saturating_add(reserved)))
}

fn lower_option(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    }
}

fn budget_status(spent: f64, limit: BudgetLimit) -> BudgetStatus {
    if spent >= limit.limit_usd {
        BudgetStatus::Exceeded {
            spent_usd: spent,
            limit_usd: limit.limit_usd,
        }
    } else if limit.limit_usd.is_finite() && spent >= limit.warn_at * limit.limit_usd {
        BudgetStatus::Warning {
            spent_usd: spent,
            limit_usd: limit.limit_usd,
        }
    } else {
        BudgetStatus::Ok
    }
}

/// Host-selected accounting identities. Descendants retain these root scopes;
/// changing models must not create a fresh budget or change the payer.
#[derive(Debug, Clone)]
pub(crate) struct ModelCallBudget {
    tracker: CostBudgetTracker,
    scopes: Vec<(BudgetScope, String)>,
    cancellation: tokio_util::sync::CancellationToken,
    limits: ThreadBudgets,
    usage_id: String,
    executing_child: Option<String>,
    remote: Option<RemoteUsageGrantBinding>,
    started_at: Instant,
    deadline: Option<Instant>,
    durable: Option<DurableBudget>,
    modeled_profile: Option<Arc<ModeledLatencyProfile>>,
    modeled_scope: String,
    classification: Arc<Mutex<Option<RoutingClassification>>>,
}

impl ModelCallBudget {
    pub(crate) fn bind_graph(&self) -> anyhow::Result<()> {
        let mut inner = self.tracker.inner.lock().map_err(|_| BudgetFailureOrigin::UsageAccounting)?;
        inner.graph_dispatch.entry(self.usage_id.clone()).or_insert_with(|| GraphDispatch {
            limits: self.limits.clone(), stopped: self.cancellation.is_cancelled(),
        });
        Ok(())
    }

    pub(crate) fn bind_child(&mut self, run_id: &str, cancellation: tokio_util::sync::CancellationToken) -> anyhow::Result<()> {
        anyhow::ensure!(run_id != self.usage_id, "Child and root run identities coincide");
        let mut inner = self.tracker.inner.lock().map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        inner.contributors.insert((self.usage_id.clone(), run_id.to_owned()), "local_run");
        self.executing_child = Some(run_id.to_owned());
        self.cancellation = cancellation;
        Ok(())
    }


    /// Capture counters without recording another accounting charge.
    pub(crate) fn snapshot_client_handoff(&self) -> anyhow::Result<ClientToolBudgetSnapshot> {
        let durable = self
            .durable
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("client_budget_durable_accounting_required"))?;
        let now = Instant::now();
        let wall_ms = chrono::Utc::now().timestamp_millis();
        let mut inner = self
            .tracker
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        anyhow::ensure!(
            !inner
                .remote_reservations
                .values()
                .any(|reservation| reservation.usage_id == self.usage_id
                    || self
                        .remote
                        .as_ref()
                        .is_some_and(|remote| reservation.usage_id == remote.accounting_id)),
            "client_budget_remote_liability_unresolved"
        );
        let scopes = self
            .scopes
            .iter()
            .map(|(scope, id)| {
                let key = (*scope, id.clone());
                ClientToolScopeSnapshot {
                    scope: *scope,
                    id: id.clone(),
                    tokens: inner.tokens.get(&key).copied().unwrap_or(0),
                    cost_usd: inner.spend.get(&key).copied().unwrap_or(0.0),
                }
            })
            .collect();
        let deadline_at_ms = self
            .deadline
            .map(|deadline| {
                let remaining = i64::try_from(deadline.saturating_duration_since(now).as_millis())?;
                wall_ms
                    .checked_add(remaining)
                    .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))
            })
            .transpose()?;
        let remote = self
            .remote
            .as_ref()
            .map(|remote| -> anyhow::Result<ClientToolRemoteSnapshot> {
                Ok(ClientToolRemoteSnapshot {
                    accounting_id: remote.accounting_id.clone(),
                    elapsed_ms: u64::try_from(
                        now.saturating_duration_since(remote.started_at).as_millis(),
                    )?,
                    activity: handoff_activity(
                        inner.runs.get(&remote.accounting_id),
                        now,
                        wall_ms,
                    )?,
                })
            })
            .transpose()?;
        let mut snapshot = ClientToolBudgetSnapshot {
            version: 1,
            owner: durable.owner.clone(),
            source_usage_id: self.usage_id.clone(),
            captured_at_ms: wall_ms,
            elapsed_root_ms: u64::try_from(
                now.saturating_duration_since(self.started_at).as_millis(),
            )?,
            deadline_at_ms,
            limits: self.limits.clone(),
            scopes,
            activity: handoff_activity(inner.runs.get(&self.usage_id), now, wall_ms)?,
            remote,
            modeled: None,
            classification: self.classification.lock().map_err(|_| BudgetFailureOrigin::UsageAccounting)?.clone(),
        };
        if self.has_modeled_limit() {
            let ledger = inner.modeled.get_mut(&self.modeled_scope).ok_or(BudgetFailureOrigin::ModeledUnavailable)?;
            // Reject an in-flight sibling while its submission or settlement
            // can still change. Sealing prevents future sends by this writer.
            anyhow::ensure!(!ledger.sealed && ledger.writer_run == self.usage_id
                && ledger.attempts.values().all(|charge| matches!(charge.disposition,
                    ModeledDisposition::Settled | ModeledDisposition::Unresolved | ModeledDisposition::SubmittedUnresolved)),
                BudgetFailureOrigin::ModeledUnavailable);
            ledger.sealed = true;
            snapshot.modeled = Some(ledger.clone());
        }
        Ok(snapshot)
    }

    /// Restore a host-owned snapshot under freshly resolved policy and authority.
    /// Existing durable scope liabilities are rebound, never replayed as charges.
    pub(crate) async fn restore_client_handoff(
        mut self,
        snapshot: &ClientToolBudgetSnapshot,
        owner: &crate::uar::runtime::actor::messages::ActorOwner,
    ) -> anyhow::Result<Self> {
        match (&snapshot.modeled, &self.modeled_profile) {
            (None, None) => {}
            (Some(saved), Some(profile)) if saved.version == 2 && saved.sealed && saved.writer_run == snapshot.source_usage_id
                && saved.profile_sha256 == profile.profile_sha256 => {}
            _ => return Err(BudgetFailureOrigin::ModeledUnavailable.into()),
        }
        let durable = self
            .durable
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("client_budget_durable_accounting_required"))?;
        let store = Arc::clone(&durable.store);
        anyhow::ensure!(
            snapshot.version == 1
                && !snapshot.source_usage_id.is_empty()
                && durable.owner == snapshot.owner
                && owner.session_owner_key()? == snapshot.owner,
            "client_budget_owner_mismatch"
        );
        snapshot.limits.validate()?;
        anyhow::ensure!(
            snapshot.scopes.len() == self.scopes.len()
                && snapshot
                    .scopes
                    .iter()
                    .map(|scope| (scope.scope, scope.id.as_str()))
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == snapshot.scopes.len()
                && snapshot
                    .scopes
                    .iter()
                    .filter(|scope| scope.scope == BudgetScope::Run)
                    .count()
                    == 1
                && snapshot.scopes.iter().all(|scope| !scope.id.is_empty()
                    && scope.cost_usd.is_finite()
                    && scope.cost_usd >= 0.0
                    && (scope.scope == BudgetScope::Run
                        || self.scopes.contains(&(scope.scope, scope.id.clone())))),
            "client_budget_scope_mismatch"
        );
        anyhow::ensure!(
            snapshot.remote.as_ref().map(|v| &v.accounting_id)
                == self.remote.as_ref().map(|v| &v.accounting_id),
            "client_budget_remote_scope_mismatch"
        );
        let now = Instant::now();
        let wall_ms = chrono::Utc::now().timestamp_millis();
        let away_ms = u64::try_from(
            wall_ms
                .checked_sub(snapshot.captured_at_ms)
                .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?,
        )
        .map_err(|_| anyhow::anyhow!("client_budget_clock_reversed"))?;
        let elapsed = snapshot
            .elapsed_root_ms
            .checked_add(away_ms)
            .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?;
        self.started_at = now
            .checked_sub(Duration::from_millis(elapsed))
            .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?;
        self.limits = self.limits.intersect(&snapshot.limits);
        let saved_deadline = snapshot
            .deadline_at_ms
            .map(|deadline| -> anyhow::Result<Instant> {
                let remaining = u64::try_from(
                    deadline
                        .checked_sub(wall_ms)
                        .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?,
                )
                .map_err(|_| anyhow::anyhow!("client_budget_deadline_exceeded"))?;
                anyhow::ensure!(remaining > 0, "client_budget_deadline_exceeded");
                now.checked_add(Duration::from_millis(remaining))
                    .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))
            })
            .transpose()?;
        self.deadline = [
            self.deadline,
            saved_deadline,
            Self::deadline(self.started_at, &self.limits)?,
        ]
        .into_iter()
        .flatten()
        .min();
        if let (Some(current), Some(saved)) = (&mut self.remote, &snapshot.remote) {
            let elapsed = saved
                .elapsed_ms
                .checked_add(away_ms)
                .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?;
            current.started_at = now
                .checked_sub(Duration::from_millis(elapsed))
                .ok_or_else(|| anyhow::anyhow!("client_budget_clock_range"))?;
        }
        let source_scope = snapshot.scopes.iter().find(|row| row.scope == BudgetScope::Run)
            .map(|row| row.id.as_str()).ok_or(BudgetFailureOrigin::ModeledUnavailable)?;
        match (&snapshot.modeled, &self.modeled_profile) {
            (Some(saved), Some(profile)) if saved.scope == source_scope
                && saved.profile_sha256 == profile.profile_sha256 => {
                let mut ledger = saved.clone();
                ledger.ceiling_ms = ledger.ceiling_ms.min(profile.ceiling_ms);
                let mut inner = self.tracker.inner.lock().map_err(|_| BudgetFailureOrigin::ModeledUnavailable)?;
                if let Some(live) = inner.modeled.get(source_scope) {
                    anyhow::ensure!(live == saved, BudgetFailureOrigin::ModeledUnavailable);
                }
                ledger.writer_run.clone_from(&self.usage_id);
                ledger.sealed = false;
                if self.modeled_scope != source_scope {
                    inner.modeled.remove(&self.modeled_scope);
                }
                self.modeled_scope = source_scope.to_owned();
                inner.modeled.insert(self.modeled_scope.clone(), ledger);
            }
            (None, None) => {}
            _ => return Err(BudgetFailureOrigin::ModeledUnavailable.into()),
        }
        *self.classification.lock().map_err(|_| BudgetFailureOrigin::UsageAccounting)? = snapshot.classification.clone();
        {
            let mut inner = self
                .tracker
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
            for scope in &snapshot.scopes {
                let key = (scope.scope, scope.id.clone());
                // Current policy's run-specific ceiling follows the retained
                // economic scope; persistent scope limits remain authoritative.
                if scope.scope == BudgetScope::Run
                    && let Some(current_id) = self
                        .scopes
                        .iter()
                        .find(|(kind, _)| *kind == BudgetScope::Run)
                    && let Some(current_limit) = inner.limits.get(current_id).copied()
                {
                    let retained = inner.limits.entry(key.clone()).or_insert(current_limit);
                    retained.limit_usd = retained.limit_usd.min(current_limit.limit_usd);
                    retained.warn_at = retained.warn_at.min(current_limit.warn_at);
                }
                let tokens = inner.tokens.entry(key.clone()).or_default();
                *tokens = (*tokens).max(scope.tokens);
                let cost = inner.spend.entry(key).or_default();
                *cost = (*cost).max(scope.cost_usd);
            }
            restore_handoff_activity(
                inner.runs.entry(self.usage_id.clone()).or_default(),
                &snapshot.activity,
                now,
                wall_ms,
            )?;
            if let Some(remote) = &snapshot.remote {
                restore_handoff_activity(
                    inner.runs.entry(remote.accounting_id.clone()).or_default(),
                    &remote.activity,
                    now,
                    wall_ms,
                )?;
            }
        }
        self.scopes = snapshot
            .scopes
            .iter()
            .map(|scope| (scope.scope, scope.id.clone()))
            .collect();
        self = self
            .with_durable_accounting(Some(store), Some(owner))
            .await?;
        self.admit()?;
        Ok(self)
    }

    pub(crate) fn for_run(
        tracker: CostBudgetTracker,
        run_id: String,
        session_id: String,
        agent_id: String,
        cancellation: tokio_util::sync::CancellationToken,
        limits: ThreadBudgets,
        remote: Option<RemoteUsageGrantBinding>,
        started_at: Instant,
    ) -> anyhow::Result<Self> {
        let deadline = Self::deadline(started_at, &limits)?;
        let usage_id = run_id.clone();
        Ok(Self {
            tracker,
            cancellation,
            limits,
            usage_id,
            executing_child: None,
            remote,
            started_at,
            deadline,
            durable: None,
            modeled_scope: run_id.clone(),
            modeled_profile: None,
            classification: Arc::default(),
            scopes: vec![
                (BudgetScope::Run, run_id),
                (BudgetScope::Session, session_id),
                (BudgetScope::Agent, agent_id),
                (BudgetScope::Global, "global".into()),
            ],
        })
    }

    fn deadline(started_at: Instant, limits: &ThreadBudgets) -> anyhow::Result<Option<Instant>> {
        limits
            .timeout_seconds
            .map(|seconds| {
                started_at
                    .checked_add(Duration::from_secs(seconds))
                    .ok_or_else(|| {
                        anyhow::anyhow!("Budget timeout exceeds the runtime clock range")
                    })
            })
            .transpose()
    }

    pub(crate) fn narrowed(&self, requested: &ThreadBudgets) -> anyhow::Result<Self> {
        let limits = self.limits.intersect(requested);
        let deadline = match (Self::deadline(self.started_at, &limits)?, self.deadline) {
            (Some(local), Some(existing)) => Some(local.min(existing)),
            (local, existing) => local.or(existing),
        };
        let narrowed = Self {
            limits,
            deadline,
            ..self.clone()
        };
        narrowed.admit()?;
        Ok(narrowed)
    }

    /// Reserve the source root's remaining finite capacity for one remote
    /// child. Other local/remote work sees the reservation immediately. The
    /// returned contract grant is a balance, not the original ceiling.
    fn reserve_remote_local(
        &self,
        requested: &ThreadBudgets,
    ) -> anyhow::Result<RemoteBudgetReservation> {
        // The remote grant protocol carries currency/tokens and wall time, but
        // cannot return model-profile attempt identities to this local ledger.
        if self.has_modeled_limit() {
            return Err(BudgetFailureOrigin::ModeledUnavailable.into());
        }
        self.admit()?;
        let requested = self.limits.intersect(requested);
        let mut inner = self
            .tracker
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        CostBudgetTracker::check_limits(&inner, &self.scopes, &requested)?;

        let run_key = &self.scopes[0];
        let session_key = &self.scopes[1];
        let (reserved_run_tokens, _) = reserved_scope(&inner, run_key);
        let (reserved_session_tokens, _) = reserved_scope(&inner, session_key);
        let run_tokens = inner.tokens.get(run_key).copied().unwrap_or(0);
        let session_tokens = inner.tokens.get(session_key).copied().unwrap_or(0);
        let token_capacity = lower_option(
            lower_remaining(
                requested.max_tokens_per_turn,
                run_tokens,
                reserved_run_tokens,
            ),
            lower_remaining(
                requested.max_tokens_per_session,
                session_tokens,
                reserved_session_tokens,
            ),
        );

        let mut cost_capacity = requested.max_cost_per_session_usd.map(|limit| {
            let (_, reserved) = reserved_scope(&inner, session_key);
            (limit - inner.spend.get(session_key).copied().unwrap_or(0.0) - reserved).max(0.0)
        });
        for key in &self.scopes {
            if let Some(limit) = inner
                .limits
                .get(key)
                .filter(|limit| limit.limit_usd.is_finite())
            {
                let (_, reserved) = reserved_scope(&inner, key);
                let remaining =
                    (limit.limit_usd - inner.spend.get(key).copied().unwrap_or(0.0) - reserved)
                        .max(0.0);
                cost_capacity =
                    Some(cost_capacity.map_or(remaining, |current| current.min(remaining)));
            }
        }

        let now = Instant::now();
        let (reserved_requests, reserved_rate_tokens, reserved_tools) =
            reserved_activity(&inner, &self.usage_id);
        let usage = inner.runs.entry(self.usage_id.clone()).or_default();
        usage.prune(now);
        let active_requests = usage
            .requests
            .iter()
            .fold(0_u64, |total, (_, count)| total.saturating_add(*count));
        let active_rate_tokens = usage
            .token_window
            .iter()
            .fold(0_u64, |total, (_, tokens)| total.saturating_add(*tokens));
        let request_capacity = requested
            .rate_limit
            .as_ref()
            .and_then(|rate| rate.requests_per_minute)
            .map(|limit| {
                u64::from(limit).saturating_sub(active_requests.saturating_add(reserved_requests))
            });
        let rate_token_capacity = requested
            .rate_limit
            .as_ref()
            .and_then(|rate| rate.tokens_per_minute)
            .map(|limit| {
                limit.saturating_sub(active_rate_tokens.saturating_add(reserved_rate_tokens))
            });
        let token_capacity = lower_option(token_capacity, rate_token_capacity);
        let tool_capacity = requested.max_tool_calls_per_turn.map(|limit| {
            u64::from(limit).saturating_sub(usage.tool_calls.saturating_add(reserved_tools))
        });
        let timeout_seconds = match self.deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(now).as_secs();
                anyhow::ensure!(remaining > 0, "Root budget timeout exceeded");
                Some(
                    requested
                        .timeout_seconds
                        .map_or(remaining, |limit| limit.min(remaining)),
                )
            }
            None => requested.timeout_seconds,
        };
        let grant = UarUsageGrant {
            max_total_tokens: token_capacity,
            max_total_cost_usd: cost_capacity,
            max_total_model_requests: request_capacity,
            max_total_tool_calls: tool_capacity,
            expires_after_seconds: timeout_seconds,
        };
        grant.validate()?;
        let id = uuid::Uuid::new_v4().to_string();
        inner.remote_reservations.insert(
            id.clone(),
            RemoteReservationState {
                scopes: self.scopes.clone(),
                usage_id: self.usage_id.clone(),
                grant: grant.clone(),
                used: Default::default(),
                child_thread_id: None,
                received_usage: false,
                submitted_messages: 0,
                deadline: Self::deadline(now, &requested)?.into_iter().chain(self.deadline).min(),
            },
        );
        Ok(RemoteBudgetReservation {
            tracker: self.tracker.clone(),
            id,
            grant,
            released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            durable: None,
            unresolved: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    fn open_model_attempt(&self) -> anyhow::Result<()> {
        let mut inner = self.tracker.inner.lock().map_err(|_| BudgetFailureOrigin::UsageAccounting)?;
        if self.cancellation.is_cancelled() {
            return Err(BudgetFailureOrigin::RootCancellation.into());
        }
        CostBudgetTracker::check_graph_limits(&mut inner, &self.scopes, &self.usage_id, &self.limits)
            .map_err(|error| error.context(BudgetFailureOrigin::Admission))?;
        for id in std::iter::once(self.usage_id.as_str())
            .chain(self.executing_child.as_deref())
            .chain(self.remote.as_ref().map(|remote| remote.accounting_id.as_str())) {
            let usage = inner.runs.entry(id.to_owned()).or_default();
            usage.opened_requests = usage.opened_requests.saturating_add(1);
        }
        Ok(())
    }

    pub(crate) fn execution_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(crate) fn admit(&self) -> anyhow::Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(BudgetFailureOrigin::RootCancellation.into());
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(BudgetFailureOrigin::RootDeadline.into());
        }
        self.tracker
            .admit(
                &self.scopes,
                &self.usage_id,
                self.executing_child.as_deref(),
                &self.limits,
                None,
                self.remote.as_ref(),
            )
            .map_err(|error| error.context(BudgetFailureOrigin::Admission))
    }

    pub(crate) fn admit_tool(&self) -> anyhow::Result<()> {
        self.admit()?;
        self.tracker
            .admit_tool(
                &self.scopes,
                &self.usage_id,
                self.executing_child.as_deref(),
                &self.limits,
                self.remote.as_ref(),
            )
            .map_err(|error| error.context(BudgetFailureOrigin::Admission))
    }

    /// Called only by the trusted host before an authorized tool attempt.
    pub(crate) async fn admit_tool_durable(&self) -> anyhow::Result<()> {
        self.admit_tool()?;
        self.admit_remote_activity(crate::uar::persistence::accounting::RemoteGrantActivity::Tool)
            .await
    }

    async fn admit_remote_activity(
        &self,
        activity: crate::uar::persistence::accounting::RemoteGrantActivity,
    ) -> anyhow::Result<()> {
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        let durable = self.durable.as_ref().ok_or(AccountingError::Unsupported)?;
        durable
            .store
            .admit_remote_grant(
                &durable.owner,
                &remote.accounting_id,
                &remote.grant,
                activity,
            )
            .await?;
        Ok(())
    }

    async fn expired(&self) {
        match self.deadline {
            Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
            None => std::future::pending::<()>().await,
        }
    }

    pub(crate) fn with_modeled_profile(mut self, profile: Option<&ModeledLatencyProfile>) -> anyhow::Result<Self> {
        if let Some(profile) = profile {
            let mut inner = self.tracker.inner.lock().map_err(|_| BudgetFailureOrigin::ModeledUnavailable)?;
            let ledger = inner.modeled.entry(self.modeled_scope.clone()).or_insert_with(|| ModeledLedger {
                version: 2, scope: self.modeled_scope.clone(), writer_run: self.usage_id.clone(), sealed: false,
                profile_sha256: profile.profile_sha256.clone(),
                ceiling_ms: profile.ceiling_ms, attempts: BTreeMap::new(),
            });
            anyhow::ensure!(ledger.profile_sha256 == profile.profile_sha256, BudgetFailureOrigin::ModeledUnavailable);
            ledger.ceiling_ms = ledger.ceiling_ms.min(profile.ceiling_ms);
            self.modeled_profile = Some(Arc::new(profile.clone()));
        }
        Ok(self)
    }

    fn modeled_attempt(&self, destination: Option<&RoutingDestination>, original_role: Option<ModeledAttemptRole>,
        role: Option<ModeledAttemptRole>, reserve: bool) -> anyhow::Result<Option<ModeledReservation>> {
        let Some(profile) = &self.modeled_profile else { return Ok(None) };
        let destination = destination.ok_or(BudgetFailureOrigin::ModeledUnavailable)?;
        let original_role = original_role.ok_or(BudgetFailureOrigin::ModeledUnavailable)?;
        let role = role.unwrap_or(original_role);
        let estimate_ms = profile.estimate_ms(destination, role).ok_or(BudgetFailureOrigin::ModeledUnavailable)?;
        let mut inner = self.tracker.inner.lock().map_err(|_| BudgetFailureOrigin::ModeledUnavailable)?;
        let ledger = inner.modeled.get_mut(&self.modeled_scope).ok_or(BudgetFailureOrigin::ModeledUnavailable)?;
        anyhow::ensure!(!ledger.sealed && ledger.writer_run == self.usage_id, BudgetFailureOrigin::ModeledUnavailable);
        ledger.check(estimate_ms)?;
        if !reserve { return Ok(None); }
        let id = uuid::Uuid::new_v4().to_string();
        ledger.attempts.insert(id.clone(), ModeledCharge {
            model: destination.model.clone(), connection_fingerprint: destination.connection_fingerprint.clone(),
            role, original_role, milliseconds: estimate_ms, disposition: ModeledDisposition::Reserved,
        });
        tracing::info!(scope = %self.modeled_scope, attempt_id = %id, model = %destination.model, ?role,
            ?original_role, estimate_ms, ceiling_ms = ledger.ceiling_ms, "Reserved modeled model attempt");
        Ok(Some(ModeledReservation { tracker: self.tracker.clone(), scope: self.modeled_scope.clone(), id, opening_polled: false, submission: Arc::default() }))
    }

    pub(crate) fn restored_classification(&self, revision: &str, fingerprint: &str) -> Option<TaskClass> {
        self.classification.lock().ok()?.as_ref().filter(|row| {
            row.revision == revision && row.connection_fingerprint == fingerprint
        }).map(|row| row.class)
    }

    pub(crate) fn remember_classification(&self, class: TaskClass, revision: &str, fingerprint: &str) {
        if let Ok(mut saved) = self.classification.lock() {
            *saved = Some(RoutingClassification { class, revision: revision.into(), connection_fingerprint: fingerprint.into() });
        }
    }

    pub(crate) fn has_modeled_limit(&self) -> bool {
        self.modeled_profile.is_some()
    }

    pub(crate) fn has_durable_accounting(&self) -> bool {
        self.durable.is_some()
    }

    pub(crate) fn check_modeled(&self, destination: &RoutingDestination, role: ModeledAttemptRole) -> anyhow::Result<()> {
        self.modeled_attempt(Some(destination), Some(role), None, false).map(|_| ())
    }

    pub(crate) fn bind_destination(&self, model: String, destination: RoutingDestination, role: Option<ModeledAttemptRole>,
        inner: Arc<dyn crate::llm::LlmDriver>) -> Arc<dyn crate::llm::LlmDriver> {
        Arc::new(BudgetedModelDriver { inner, model, destination: Some(destination), role, budget: self.clone() })
    }

    #[cfg(test)]
    pub(crate) fn bind(
        &self,
        model: String,
        inner: Arc<dyn crate::llm::LlmDriver>,
    ) -> Arc<dyn crate::llm::LlmDriver> {
        Arc::new(BudgetedModelDriver {
            inner,
            model,
            destination: None,
            role: None,
            budget: self.clone(),
        })
    }
}

impl RemoteBudgetReservation {
    pub(crate) fn grant(&self) -> &UarUsageGrant {
        &self.grant
    }

    pub(crate) fn is_released(&self) -> bool {
        self.released.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn check_active(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.released.load(std::sync::atomic::Ordering::Acquire),
            "Remote budget reservation has been released"
        );
        let inner = self
            .tracker
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        anyhow::ensure!(
            inner.remote_reservations.contains_key(&self.id),
            "Remote budget reservation is unavailable"
        );
        Ok(())
    }

    /// A peer without a usable receipt retains unknown durable liability.
    /// Conservatively occupy finite live-tracker capacity without claiming this
    /// is a confirmed provider charge or authorizing durable release.
    pub(crate) fn retain_unknown_usage(&self) -> anyhow::Result<()> {
        self.check_active()?;
        self.unresolved.store(true, std::sync::atomic::Ordering::Release);
        // reserved_scope / reserved_activity already withhold the unused
        // balance. The ceiling is never a peer usage receipt.
        Ok(())
    }

    /// Charge a monotonic cumulative peer receipt while retaining all unused
    /// capacity for this child. A malformed or over-budget receipt does not
    /// release the reservation.
    fn record_cumulative_local(&self, receipt: UarUsageReceipt) -> anyhow::Result<()> {
        receipt.validate()?;
        self.check_active()?;
        let mut inner = self
            .tracker
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        let current = inner
            .remote_reservations
            .get(&self.id)
            .ok_or_else(|| anyhow::anyhow!("Remote budget reservation is unavailable"))?
            .clone();
        anyhow::ensure!(
            receipt.total_tokens >= current.used.total_tokens
                && receipt.cost_usd + f64::EPSILON >= current.used.cost_usd
                && receipt.model_requests >= current.used.model_requests
                && receipt.tool_calls >= current.used.tool_calls,
            "Remote usage receipt is not cumulative"
        );
        let grant_status = (|| {
            if let Some(limit) = current.grant.max_total_tokens {
                anyhow::ensure!(
                    receipt.total_tokens <= limit,
                    "Remote token grant was exceeded"
                );
            }
            if let Some(limit) = current.grant.max_total_cost_usd {
                anyhow::ensure!(
                    receipt.cost_usd <= limit + f64::EPSILON,
                    "Remote cost grant was exceeded"
                );
            }
            if let Some(limit) = current.grant.max_total_tool_calls {
                anyhow::ensure!(
                    receipt.tool_calls <= limit,
                    "Remote tool-call grant was exceeded"
                );
            }
            if let Some(limit) = current.grant.max_total_model_requests {
                anyhow::ensure!(
                    receipt.model_requests <= limit,
                    "Remote model-request grant was exceeded"
                );
            }
            Ok::<(), anyhow::Error>(())
        })();

        let delta_tokens = receipt.total_tokens - current.used.total_tokens;
        let delta_cost = receipt.cost_usd - current.used.cost_usd;
        let delta_requests = receipt.model_requests - current.used.model_requests;
        let delta_tools = receipt.tool_calls - current.used.tool_calls;
        for id in std::iter::once(&current.usage_id).chain(current.child_thread_id.as_ref()) {
            let usage = inner.runs.entry(id.clone()).or_default();
            usage.total_tokens = usage.total_tokens.saturating_add(delta_tokens);
            usage.cost_usd = (usage.cost_usd + delta_cost).max(0.0);
            usage.total_requests = usage.total_requests.saturating_add(delta_requests);
            usage.opened_requests = usage.opened_requests.saturating_add(delta_requests);
            usage.tool_calls = usage.tool_calls.saturating_add(delta_tools);
        }
        for key in &current.scopes {
            *inner.tokens.entry(key.clone()).or_default() = inner
                .tokens
                .get(key)
                .copied()
                .unwrap_or(0)
                .saturating_add(delta_tokens);
            *inner.spend.entry(key.clone()).or_default() =
                (inner.spend.get(key).copied().unwrap_or(0.0) + delta_cost).max(0.0);
        }
        let stored = inner.remote_reservations.get_mut(&self.id)
            .ok_or_else(|| anyhow::anyhow!("Remote budget reservation disappeared"))?;
        stored.used = receipt;
        stored.received_usage = true;
        grant_status
    }

    /// Release only when the host proves no dispatch occurred or the exact
    /// remote task confirms terminal cleanup.
    fn release_confirmed_local(&self, disposition: &'static str) -> anyhow::Result<()> {
        if self.is_released() {
            return Ok(());
        }
        let mut inner = self
            .tracker
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        if self.is_released() {
            return Ok(());
        }
        let removed = inner
            .remote_reservations
            .remove(&self.id)
            .ok_or_else(|| anyhow::anyhow!("Remote budget reservation is unavailable"))?;
        let now = Instant::now();
        if let Some(child_id) = removed.child_thread_id {
            inner.released_remote.insert((removed.usage_id.clone(), self.id.clone()), serde_json::json!({
                "child_thread_id": child_id, "grant": removed.grant,
                "submitted_messages": removed.submitted_messages,
                "observed": removed.used, "disposition": disposition,
            }));
        }
        let usage = inner.runs.entry(removed.usage_id).or_default();
        usage.prune(now);
        // The source has no trustworthy peer-side timestamps. Keep the full
        // reservation while work is live, then conservatively attribute actual
        // traffic at confirmed settlement so capacity cannot widen on close.
        if removed.used.model_requests > 0 {
            usage.requests.push_back((now, removed.used.model_requests));
        }
        if removed.used.total_tokens > 0 {
            usage
                .token_window
                .push_back((now, removed.used.total_tokens));
        }
        self.released
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

struct BudgetedModelDriver {
    destination: Option<RoutingDestination>,
    role: Option<ModeledAttemptRole>,
    inner: Arc<dyn crate::llm::LlmDriver>,
    model: String,
    budget: ModelCallBudget,
}

#[async_trait::async_trait]
impl crate::llm::LlmDriver for BudgetedModelDriver {
    fn with_bound_model(&self, model: &str) -> anyhow::Result<Arc<dyn crate::llm::LlmDriver>> {
        let same_destination = self.destination.as_ref().is_some_and(|binding| binding.model == model);
        anyhow::ensure!(!self.budget.has_modeled_limit() || same_destination, BudgetFailureOrigin::ModeledUnavailable);
        Ok(Arc::new(Self {
            inner: self.inner.with_bound_model(model)?,
            model: if same_destination { self.model.clone() } else { model.to_owned() },
            destination: self.destination.clone().filter(|binding| binding.model == model),
            role: self.role,
            budget: self.budget.clone(),
        }))
    }

    fn supports_admitted_inline_images(&self) -> bool {
        self.inner.supports_admitted_inline_images()
    }

    fn prepared_final_wire_budget(&self, request: &crate::llm::LlmRequest) -> anyhow::Result<crate::llm::PreparedFinalWireBudget> {
        self.inner.prepared_final_wire_budget(request)
    }

    async fn stream(
        &self,
        mut request: crate::llm::LlmRequest,
    ) -> anyhow::Result<crate::llm::ExternalDriverStream> {
        use futures::StreamExt;
        self.budget
            .narrow_team_output_cap(&mut request)
            .await
            .map_err(|error| error.context(BudgetFailureOrigin::Admission))?;
        self.budget.admit()?;
        let retry = MODEL_RETRY.try_with(|retry| *retry).unwrap_or(false);
        let mut reservation = self.budget.modeled_attempt(self.destination.as_ref(), self.role,
            retry.then_some(ModeledAttemptRole::Retry), true).map_err(mark_unsent_refusal)?;
        self.budget
            .tracker
            .admit(
                &self.budget.scopes,
                &self.budget.usage_id,
                self.budget.executing_child.as_deref(),
                &self.budget.limits,
                Some(&self.model),
                self.budget.remote.as_ref(),
            )
            .map_err(|error| error.context(BudgetFailureOrigin::Admission))?;
        // Only a durable reservation needs final-wire evidence. Preserve the
        // untracked/no-durable path, including mock and helper driver use,
        // without asking it to certify a provider representation.
        let prepared_final_wire_budget = if self.budget.durable.is_some()
            && request.budget_contract.is_some()
        {
            Some(
                crate::llm::LlmDriver::prepared_final_wire_budget(self.inner.as_ref(), &request)
                    .map_err(|error| error.context(BudgetFailureOrigin::Admission))?,
            )
        } else {
            None
        };
        let durable_call = self
            .budget
            .begin_call(&self.model, &request, prepared_final_wire_budget, reservation.as_ref().map(|row| row.id.as_str()))
            .await
            .map_err(|error| mark_unsent_refusal(error.context(BudgetFailureOrigin::Admission)))?;
        let bounded_image_reservation = durable_call.as_ref().and_then(|call| call.bounded_image_reservation);
        let opening_polled = std::sync::atomic::AtomicBool::new(false);
        let opened = tokio::select! {
            biased;
            _ = self.budget.cancellation.cancelled() => Err(BudgetFailureOrigin::RootCancellation),
            () = self.budget.expired() => Err(BudgetFailureOrigin::RootDeadline),
            result = async {
                crate::llm::orchestrator::revalidate_provider_skills().await?;
                self.budget.open_model_attempt()?;
                opening_polled.store(true, std::sync::atomic::Ordering::Release);
                let open = async {
                    if let Some(reservation) = bounded_image_reservation {
                        BOUNDED_IMAGE_RESERVATION.scope(reservation, self.inner.stream(request)).await
                    } else {
                        self.inner.stream(request).await
                    }
                };
                if let Some(reservation) = &mut reservation {
                    reservation.opening_polled = true;
                    let result = MODELED_SUBMISSION.scope(Arc::clone(&reservation.submission), open).await;
                    if result.is_ok() {
                        reservation.submission.store(2, std::sync::atomic::Ordering::Release);
                        reservation.record(ModeledDisposition::Submitted);
                    }
                    result
                } else {
                    open.await
                }
            } => Ok(result),
        };
        let mut stream = match opened.map_err(anyhow::Error::from).and_then(|result| result) {
            Ok(stream) => stream,
            Err(reason) => {
                if (!opening_polled.load(std::sync::atomic::Ordering::Acquire)
                    || crate::llm::orchestrator::skill_refused_before_submission(&reason)
                    || reason.is::<crate::llm::liter_driver::BoundedImageReservationMismatch>())
                    && let Some(call) = &durable_call {
                    // An unpolled opening or a skill refusal proven by the leaf
                    // before submission has no provider liability.
                    call.usage(Some(0.0), 0, true).await
                        .map_err(|error| error.context(BudgetFailureOrigin::UsageAccounting))?;
                }
                return Err(reason);
            }
        };
        let budget = self.budget.clone();
        let model = self.model.clone();
        Ok(Box::pin(async_stream::stream! {
            let mut charged = 0.0_f64;
            let mut charged_tokens = 0_u64;
            let mut last_price = None;
            let mut reported_usage = false;
            let mut confirmed_usage = false;
            let mut stream_failed = false;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = budget.cancellation.cancelled() => {
                        yield Err(BudgetFailureOrigin::RootCancellation.into());
                        break;
                    }
                    () = budget.expired() => {
                        yield Err(BudgetFailureOrigin::RootDeadline.into());
                        break;
                    }
                    next = stream.next() => next,
                };
                let Some(event) = next else {
                    break;
                };
                stream_failed |= event.is_err() || matches!(&event, Ok(crate::normalized::NormalizedEvent::Error { .. }));
                if let Ok(crate::normalized::NormalizedEvent::Usage {
                    prompt_tokens, completion_tokens, cached_tokens, cache_creation_tokens, ..
                }) = &event {
                    let price = crate::llm::catalog::estimate_cost_with_cache_write(
                        &model, u64::from(*prompt_tokens), u64::from(*completion_tokens),
                        u64::from(cached_tokens.unwrap_or(0)),
                        u64::from(cache_creation_tokens.unwrap_or(0)),
                    );
                    if !reported_usage {
                        if let Err(error) = budget.tracker.record_usage_report(&budget.usage_id, budget.executing_child.as_deref(), budget.remote.as_ref(), price.is_some(), false) {
                            yield Err(error.context(BudgetFailureOrigin::UsageAccounting));
                            break;
                        }
                        reported_usage = true;
                    }
                    let cost = price.unwrap_or(charged);
                    // Replace this request's cumulative estimate, not add it
                    // again. Later cache counts may reduce that estimate.
                    let delta = cost - charged;
                    // Count usage even for models without a catalog price.
                    // Repeated cumulative events are not new tokens; a later
                    // smaller report cannot refund already observed usage.
                    let tokens = u64::from(*prompt_tokens) + u64::from(*completion_tokens);
                    let new_tokens = tokens.saturating_sub(charged_tokens);
                    // Record received evidence before a durable write or a
                    // diagnostic yield can suspend this producer at a cut.
                    let observed = if delta != 0.0 || new_tokens > 0 {
                        budget.tracker.record_call(
                            &budget.scopes, &budget.usage_id, budget.executing_child.as_deref(),
                            budget.remote.as_ref(), delta, new_tokens,
                        )
                    } else {
                        Ok(())
                    };
                    if let Some(call) = &durable_call {
                        if let Err(error) = call.usage(price, charged_tokens.max(tokens), false).await {
                            tracing::warn!(%error, call_id = %call.identity.call_id, "Durable usage remains pending");
                            yield Ok(crate::normalized::NormalizedEvent::Custom { source: "uar.accounting".into(), event_name: "unresolved".into(),
                                payload: serde_json::json!({"callId": call.identity.call_id, "state": "pending"}) });
                        }
                    }
                    if let Err(error) = observed {
                        yield Err(error.context(BudgetFailureOrigin::UsageAccounting));
                        break;
                    }
                    last_price = price;
                    charged = cost;
                    charged_tokens = charged_tokens.max(tokens);

                }
                // A partial cumulative report followed by cancellation is not
                // a terminal provider counter and cannot release a reservation.
                if matches!(&event, Ok(crate::normalized::NormalizedEvent::Done)) && reported_usage && !confirmed_usage && !stream_failed {
                    let mut settled = last_price.is_some();
                    if let Some(call) = &durable_call {
                        if let Err(error) = call.usage(last_price, charged_tokens, true).await {
                            settled = false;
                            tracing::warn!(%error, call_id = %call.identity.call_id, "Execution completed with unresolved durable accounting");
                            // Retain a replayable host-observed receipt rather than
                            // treating failed persistence as a refund. The existing
                            // trusted-host reconciliation route owns later replay.
                            yield Ok(crate::normalized::NormalizedEvent::Custom { source: "uar.accounting".into(), event_name: "unresolved".into(),
                                payload: serde_json::json!({"callId": call.identity.call_id, "state": "pending",
                                    "runId": call.identity.run_id, "attempt": call.identity.attempt,
                                    "terminalUsage": {"costUsd": last_price, "tokens": charged_tokens,
                                        "evidence": call.terminal_evidence()}}) });
                        }
                    }
                    if settled {
                        if let Err(error) = budget.tracker.record_usage_report(&budget.usage_id, budget.executing_child.as_deref(), budget.remote.as_ref(), true, true) { yield Err(error.context(BudgetFailureOrigin::UsageAccounting)); break; }
                    }
                    confirmed_usage = true;
                }
                if !stream_failed && matches!(&event, Ok(crate::normalized::NormalizedEvent::Done))
                    && let Some(reservation) = &reservation {
                    reservation.record(ModeledDisposition::Settled);
                }
                yield event;
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::llm::{LlmRequest, mock_driver::MockLlmDriver};
    use crate::normalized::NormalizedEvent;
    use crate::uar::persistence::providers::memory::InMemoryProvider;
    use crate::uar::runtime::context::budget::RequestBudgetContract;

    fn request() -> LlmRequest {
        LlmRequest {
            messages: vec![serde_json::json!({"role": "user", "content": "delegate"})],
            tools: Vec::new(),
            output_token_cap: None,
            tool_choice: None,
            parallel_tool_calls: None,
            cache_strategy: None,
            thinking_config: None,
            anthropic_system: None,
            extra_params: None,
            budget_contract: None,
        }
    }

    struct UnsupportedFinalWireDriver {
        streams: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::llm::LlmDriver for UnsupportedFinalWireDriver {
        async fn stream(
            &self,
            _request: LlmRequest,
        ) -> anyhow::Result<crate::llm::ExternalDriverStream> {
            self.streams.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    #[tokio::test]
    async fn accumulates_and_crosses_thresholds() {
        let t = CostBudgetTracker::new();
        t.set_limit(
            BudgetScope::Task,
            "t1",
            BudgetLimit {
                limit_usd: 1.0,
                warn_at: 0.8,
            },
        )
        .await;

        assert_eq!(
            t.record(BudgetScope::Task, "t1", 0.5).await,
            BudgetStatus::Ok
        );
        assert!(matches!(
            t.record(BudgetScope::Task, "t1", 0.35).await,
            BudgetStatus::Warning { .. }
        ));
        assert!(t.record(BudgetScope::Task, "t1", 0.2).await.is_exceeded());
        assert!((t.spent(BudgetScope::Task, "t1").await - 1.05).abs() < 1e-9);
    }

    #[tokio::test]
    async fn no_limit_never_warns() {
        let t = CostBudgetTracker::new();
        assert_eq!(
            t.record(BudgetScope::Global, "g", 1000.0).await,
            BudgetStatus::Ok
        );
    }

    #[tokio::test]
    async fn child_usage_charges_root_and_exhaustion_refuses_spawns_and_model_calls() {
        let tracker = CostBudgetTracker::new();
        let root_budget = ModelCallBudget::for_run(
            tracker.clone(),
            "root-run".to_owned(),
            "root-session".to_owned(),
            "root-agent".to_owned(),
            tokio_util::sync::CancellationToken::new(),
            ThreadBudgets {
                max_tokens_per_turn: Some(5),
                ..ThreadBudgets::default()
            },
            None,
            Instant::now(),
        )
        .expect("root budget is valid");
        let child_budget = root_budget
            .narrowed(&ThreadBudgets::default())
            .expect("child starts under the root budget");
        let provider = Arc::new(MockLlmDriver::new(vec![vec![
            NormalizedEvent::Usage {
                prompt_tokens: 3,
                completion_tokens: 2,
                total_tokens: 5,
                cached_tokens: None,
                cache_creation_tokens: None,
                uncached_input_tokens: None,
            },
            NormalizedEvent::Done,
        ]]));
        let child_driver =
            child_budget.bind("peer-provider/peer-model".to_owned(), provider.clone());

        let mut stream = child_driver
            .stream(request())
            .await
            .expect("first child model call is admitted");
        while let Some(event) = stream.next().await {
            event.expect("child model event succeeds");
        }

        let usage = tracker.run_usage("root-run");
        assert_eq!(usage.total_tokens, 5);
        assert_eq!(usage.model_requests, 1);

        let spawn_error = root_budget
            .narrowed(&ThreadBudgets::default())
            .expect_err("an exhausted root refuses another child spawn");
        assert!(matches!(
            spawn_error.downcast_ref::<BudgetFailureOrigin>(),
            Some(BudgetFailureOrigin::Admission)
        ));
        assert_eq!(
            spawn_error.root_cause().to_string(),
            "run token budget exceeded"
        );

        let model_error = match child_driver.stream(request()).await {
            Ok(_) => panic!("an exhausted root must refuse another child model call"),
            Err(error) => error,
        };
        assert!(matches!(
            model_error.downcast_ref::<BudgetFailureOrigin>(),
            Some(BudgetFailureOrigin::Admission)
        ));
        assert_eq!(
            model_error.root_cause().to_string(),
            "run token budget exceeded"
        );
        assert_eq!(
            provider.call_count(),
            1,
            "the refused call must not reach the provider"
        );
    }

    #[tokio::test]
    async fn durable_contract_without_final_wire_evidence_refuses_before_inner_stream() {
        let mut budget = ModelCallBudget::for_run(
            CostBudgetTracker::new(),
            "synthetic-durable-run".to_owned(),
            "synthetic-durable-session".to_owned(),
            "synthetic-durable-agent".to_owned(),
            tokio_util::sync::CancellationToken::new(),
            ThreadBudgets::default(),
            None,
            Instant::now(),
        )
        .expect("synthetic budget is valid");
        // Synthetic seam coverage only: a nonempty durable capability reaches
        // the final-wire admission branch, but refusal happens before it can
        // mutate this non-durable in-memory store or enter the fake stream.
        budget.durable = Some(DurableBudget {
            store: Arc::new(InMemoryProvider::new()),
            owner: "synthetic-verified-owner".to_owned(),
            scopes: Vec::new(),
            source_reservation: None,
        });
        let inner = Arc::new(UnsupportedFinalWireDriver {
            streams: AtomicUsize::new(0),
        });
        let driver = budget.bind("openai/gpt-4o-mini".to_owned(), inner.clone());
        let mut contract_request = request();
        contract_request.output_token_cap = Some(8);
        contract_request.budget_contract = Some(RequestBudgetContract::synthetic_exact(
            "http://synthetic-final-wire.invalid/v1",
        ));

        let error = match driver.stream(contract_request).await {
            Ok(_) => panic!("durable contract without final-wire evidence must refuse"),
            Err(error) => error,
        };
        assert!(matches!(
            error.downcast_ref::<BudgetFailureOrigin>(),
            Some(BudgetFailureOrigin::Admission)
        ));
        assert!(
            error
                .root_cause()
                .to_string()
                .contains("no supported final-wire budget contract")
        );
        assert_eq!(
            inner.streams.load(Ordering::SeqCst),
            0,
            "unsupported final-wire evidence must refuse before inner dispatch"
        );
    }
}

/// Host capability captured once; descendants inherit the same economic scopes.
#[derive(Debug, Clone)]
struct DurableBudget {
    store: Arc<dyn PersistenceLayer>,
    owner: String,
    scopes: Vec<ScopeBinding>,
    source_reservation: Option<CallIdentity>,
}
#[derive(Debug, Clone)]
struct DurableCall {
    store: Arc<dyn PersistenceLayer>,
    identity: CallIdentity,
    bounded_image_reservation: Option<BoundedImageReservation>,
}
impl DurableCall {
    fn terminal_evidence(&self) -> String {
        format!("host-confirmed-terminal:{}", self.identity.key())
    }

    async fn usage(&self, cost: Option<f64>, tokens: u64, terminal: bool) -> anyhow::Result<()> {
        let recorded = self
            .store
            .record_accounting_usage(&CallUsage {
                identity: self.identity.clone(),
                cost_usd: cost,
                tokens,
                terminal,
                evidence: terminal.then(|| self.terminal_evidence()),
            })
            .await?;
        if terminal
            && recorded.state != crate::uar::persistence::accounting::AccountingState::Settled
        {
            return Err(AccountingError::Unresolved.into());
        }
        Ok(())
    }
}
impl CostBudgetTracker {
    pub(crate) fn accounting_owner(&self, run: &str) -> Option<String> {
        self.inner.lock().ok()?.accounting_owners.get(run).cloned()
    }
}
impl ModelCallBudget {
    /// Preserve explicit untracked, unlimited development execution; a configured
    /// financial/token envelope or remote grant cannot use that compatibility path.
    pub(crate) fn has_configured_limits(&self) -> bool {
        self.remote.is_some()
            || self.limits.max_cost_per_session_usd.is_some()
            || self.limits.max_tokens_per_turn.is_some()
            || self.limits.max_tokens_per_session.is_some()
            || self.tracker.inner.lock().map_or(true, |inner| {
                self.scopes.iter().any(|key| {
                    inner
                        .limits
                        .get(key)
                        .is_some_and(|limit| limit.limit_usd.is_finite())
                })
            })
    }

    /// Capture persistence and the complete middleware-verified principal in the host.
    pub(crate) async fn with_durable_accounting(
        mut self,
        store: Option<Arc<dyn PersistenceLayer>>,
        owner: Option<&crate::uar::runtime::actor::messages::ActorOwner>,
    ) -> anyhow::Result<Self> {
        let store = store.ok_or(AccountingError::Unsupported)?;
        match store.durable_store_eligibility() {
            crate::uar::persistence::DurableStoreEligibility::RemoteNotAttested => {
                anyhow::bail!("remote_surreal_durability_not_attested");
            }
            crate::uar::persistence::DurableStoreEligibility::UnsupportedBackend => {
                anyhow::bail!("durable_storage_unsupported");
            }
            crate::uar::persistence::DurableStoreEligibility::LocalDurable
            | crate::uar::persistence::DurableStoreEligibility::RemoteAttested => {}
        }
        anyhow::ensure!(
            store.supports_durable_accounting(),
            "durable_accounting_unsupported"
        );
        let owner = owner
            .and_then(|owner| owner.credential_principal())
            .ok_or_else(|| anyhow::anyhow!("accounting_verified_principal_required"))?
            .storage_key();
        let configured = self
            .tracker
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?
            .limits
            .clone();
        let mut scopes = Vec::new();
        // Only the exact pending reservation in this same durable store proves
        // shared economic authority. A different deployment must enforce its
        // own house budget; team grants also retain normal economic scopes.
        let mut shared_source = None;
        if let Some(remote) = &self.remote {
            let state = store
                .admit_remote_grant(
                    &owner,
                    &remote.accounting_id,
                    &remote.grant,
                    crate::uar::persistence::accounting::RemoteGrantActivity::Inspect,
                )
                .await?;
            if let Some(expires_at) = state.expires_at {
                let remaining = (expires_at - chrono::Utc::now())
                    .to_std()
                    .map_err(|_| anyhow::anyhow!("remote_grant_expired"))?;
                let deadline = Instant::now()
                    .checked_add(remaining)
                    .ok_or_else(|| anyhow::anyhow!("remote_grant_deadline_invalid"))?;
                self.deadline = Some(
                    self.deadline
                        .map_or(deadline, |current| current.min(deadline)),
                );
            }
            let id = ScopeIdentity {
                owner: owner.clone(),
                scope: "remote_destination".into(),
                scope_id: remote.accounting_id.clone(),
            };
            let limits = ScopeLimits {
                cost_usd: remote.grant.max_total_cost_usd,
                tokens: remote.grant.max_total_tokens,
            };
            let row = store.ensure_accounting_scope(&id, &limits).await?;
            scopes.push(ScopeBinding {
                identity: id,
                generation: row.generation,
            });
            if let Some(digest) = remote.accounting_id.strip_prefix("a2a:") {
                if let Some(source) = store.get_accounting_delegation(digest).await? {
                    anyhow::ensure!(
                        source.state
                            == crate::uar::persistence::accounting::AccountingState::Pending
                            && source.admission.model == "remote-delegation"
                            && source.admission.reserved_cost_usd
                                == remote.grant.max_total_cost_usd
                            && source.admission.reserved_tokens == remote.grant.max_total_tokens,
                        "shared source accounting reservation is not live or does not match the grant"
                    );
                    shared_source = Some(source.admission.identity);
                }
            }
        }
        if shared_source.is_none() {
            for (kind, id) in &self.scopes {
                let identity = ScopeIdentity {
                    owner: if *kind == BudgetScope::Global {
                        "deployment".into()
                    } else {
                        owner.clone()
                    },
                    scope: kind.as_str().into(),
                    scope_id: id.clone(),
                };
                let mut limits = ScopeLimits {
                    cost_usd: configured
                        .get(&(*kind, id.clone()))
                        .map(|v| v.limit_usd)
                        .filter(|v| v.is_finite()),
                    tokens: None,
                };
                if *kind == BudgetScope::Run {
                    limits.tokens = self.limits.max_tokens_per_turn;
                }
                if *kind == BudgetScope::Session {
                    limits.tokens = self.limits.max_tokens_per_session;
                    if let Some(cost) = self.limits.max_cost_per_session_usd {
                        limits.cost_usd = Some(limits.cost_usd.map_or(cost, |v| v.min(cost)));
                    }
                }
                let row = store.ensure_accounting_scope(&identity, &limits).await?;
                scopes.push(ScopeBinding {
                    identity,
                    generation: row.generation,
                });
            }
        }
        self.tracker
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?
            .accounting_owners
            .insert(self.usage_id.clone(), owner.clone());
        self.durable = Some(DurableBudget {
            store,
            owner,
            scopes,
            source_reservation: shared_source,
        });
        Ok(self)
    }

    fn projected_call(
        &self, durable: &DurableBudget, model: &str, request: &crate::llm::LlmRequest,
        prepared_final_wire_budget: Option<crate::llm::PreparedFinalWireBudget>, attempt_id: Option<&str>,
    ) -> anyhow::Result<(CallAdmission, &'static str)> {
        let (input, output, reservation_source) = if let Some(contract) = &request.budget_contract {
            let prepared = prepared_final_wire_budget.ok_or(AccountingError::Unresolved)?;
            let uncertainty = u64::try_from(contract.limits.count_uncertainty_tokens)?;
            let output_ceiling = u64::try_from(contract.limits.output_tokens)?;
            anyhow::ensure!(
                prepared.output_tokens <= output_ceiling,
                "prepared final-wire output exceeds the host budget contract"
            );
            let reasoning = u64::try_from(contract.limits.additional_reasoning_tokens)?;
            let input = prepared
                .input_tokens
                .checked_add(uncertainty)
                .ok_or_else(|| anyhow::anyhow!("input reservation overflow"))?;
            let output = prepared
                .output_tokens
                .checked_add(reasoning)
                .ok_or_else(|| anyhow::anyhow!("output reservation overflow"))?;
            (
                Some(input),
                Some(output),
                "liter_prepared_final_wire_contract",
            )
        } else if let Some(remote) = self
            .remote
            .as_ref()
            .filter(|remote| remote.accounting_id.starts_with("team-budget:"))
        {
            let total = remote
                .grant
                .max_total_tokens
                .ok_or_else(|| anyhow::anyhow!("team token allocation is missing"))?;
            let (input, allocated_output) = team_token_allocation(total)?;
            let output = u64::from(
                request
                    .output_token_cap
                    .ok_or_else(|| anyhow::anyhow!("team request has no output token cap"))?,
            );
            anyhow::ensure!(
                output <= allocated_output,
                "team request output token cap exceeds its host allocation"
            );
            // The host chooses this finite split; it is not a measured provider
            // input count and therefore does not qualify a settings-only route.
            (
                Some(input),
                Some(output),
                "team_host_input_allowance_and_output_cap",
            )
        } else {
            let info = model.split_once('/').and_then(|(provider, model)| {
                crate::llm::catalog::ModelCatalog::global().model(provider, model)
            });
            // An explicit request output cap bounds the output reservation, so a
            // capped turn is not refused for the model's full output window. The
            // input side keeps the full catalog context window as its reserve.
            let context = info.map(|m| m.limits.context_window).filter(|v| *v > 0);
            let catalog_output = info.map(|m| m.limits.max_output).filter(|v| *v > 0);
            let request_cap = request.output_token_cap.filter(|cap| *cap > 0).map(u64::from);
            match request_cap.zip(catalog_output) {
                Some((cap, max)) => (context, Some(cap.min(max)), "catalog_context_and_request_output_cap"),
                None => (context, catalog_output, "catalog_context_and_output"),
            }
        };
        let tokens = input
            .zip(output)
            .and_then(|(input, output)| input.checked_add(output));
        if request.budget_contract.as_ref().is_some_and(|contract| contract.bounded_image_wire_model().is_some()) {
            anyhow::ensure!(
                self.has_configured_limits() && tokens.is_some()
                    && prepared_final_wire_budget.is_some_and(|proof| proof.bounded_image_wire_sha256.is_some()),
                AccountingError::Unresolved
            );
        }
        let cost = input.zip(output).and_then(|(input, output)| {
            // Reserve the most expensive input category; cache writes can cost
            // more than uncached input and cannot be silently discounted.
            let plain =
                crate::llm::catalog::estimate_cost_with_cache_write(model, input, output, 0, 0)?;
            let writes = crate::llm::catalog::estimate_cost_with_cache_write(
                model, input, output, 0, input,
            )?;
            let reads = crate::llm::catalog::estimate_cost_with_cache_write(
                model, input, output, input, 0,
            )?;
            Some(plain.max(writes).max(reads))
        });
        let identity = CallIdentity {
            owner: durable.owner.clone(),
            run_id: self.usage_id.clone(),
            call_id: attempt_id.map(str::to_owned).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            attempt: 1,
        };
        Ok((CallAdmission {
            identity, model: model.into(), scopes: durable.scopes.clone(), reserved_cost_usd: cost,
            reserved_tokens: tokens, source_reservation: durable.source_reservation.clone(),
        }, reservation_source))
    }

    pub(crate) async fn check_prepared_charge(&self, pricing_model: &str, driver: &dyn crate::llm::LlmDriver,
        request: &crate::llm::LlmRequest) -> anyhow::Result<()> {
        self.admit()?;
        let Some(durable) = &self.durable else { return Ok(()) };
        let check = async {
            let mut request = request.clone();
            self.narrow_team_output_cap(&mut request).await?;
            let prepared = if request.budget_contract.is_some() {
                Some(driver.prepared_final_wire_budget(&request)?)
            } else { None };
            let (projection, _) = self.projected_call(durable, pricing_model, &request, prepared, Some("preview"))?;
            for binding in &durable.scopes {
                let mut scope = durable.store.get_accounting_scope(&binding.identity).await?
                    .ok_or(AccountingError::Missing)?;
                crate::uar::persistence::accounting::reserve(&mut scope, &projection)?;
            }
            Ok::<_, anyhow::Error>(())
        };
        check.await.map_err(|error| error.context(BudgetFailureOrigin::Admission))
    }

    async fn begin_call(
        &self,
        model: &str,
        request: &crate::llm::LlmRequest,
        prepared_final_wire_budget: Option<crate::llm::PreparedFinalWireBudget>,
        attempt_id: Option<&str>,
    ) -> anyhow::Result<Option<DurableCall>> {
        self.admit_remote_activity(crate::uar::persistence::accounting::RemoteGrantActivity::Model)
            .await?;
        let Some(durable) = &self.durable else {
            return Ok(None);
        };
        let (admission, reservation_source) = self.projected_call(
            durable, model, request, prepared_final_wire_budget, attempt_id,
        )?;
        let identity = admission.identity.clone();
        let tokens = admission.reserved_tokens;
        let admitted = durable
            .store
            .admit_accounting_call(&admission)
            .await
            .map_err(|error| {
                // Only this closed, field-free error enum may supply a cause.
                // Provider/storage error chains and request content stay private;
                // `storage_error_kind` is a closed label derived from the chain, never its text.
                let cause = error
                    .downcast_ref::<AccountingError>()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "accounting_admission_unavailable".to_owned());
                let reference = uuid::Uuid::new_v4();
                tracing::error!(
                    run_id = %self.usage_id,
                    stage = "model_call_admission",
                    category = BudgetFailureOrigin::Admission.category(),
                    cause,
                    storage_error_kind = storage_error_kind(&error),
                    storage_error_detail = storage_error_detail(&error),
                    diagnostic_reference = %reference,
                    reservation_source,
                    reserved_tokens = ?tokens,
                    configured_turn_token_limit = ?self.limits.max_tokens_per_turn,
                    configured_session_token_limit = ?self.limits.max_tokens_per_session,
                    "Model call budget admission refused"
                );
                error
            })?;
        let bounded_image_reservation = if let Some(wire_sha256) =
            prepared_final_wire_budget.and_then(|proof| proof.bounded_image_wire_sha256)
        {
            use sha2::{Digest as _, Sha256};

            anyhow::ensure!(admitted.admission == admission
                && admitted.state == crate::uar::persistence::accounting::AccountingState::Pending,
                AccountingError::IdentityConflict);
            Some(BoundedImageReservation {
                wire_sha256,
                call_identity_sha256: Sha256::digest(admitted.admission.identity.key().as_bytes()).into(),
                reserved_tokens: admitted.admission.reserved_tokens.ok_or(AccountingError::Unresolved)?,
                revision: admitted.revision,
            })
        } else { None };
        Ok(Some(DurableCall {
            store: durable.store.clone(),
            identity,
            bounded_image_reservation,
        }))
    }

    /// Keep every team provider dispatch within the remaining durable grant.
    /// Exact final-wire contracts already carry their own counted budget and are
    /// deliberately left unchanged.
    async fn narrow_team_output_cap(
        &self,
        request: &mut crate::llm::LlmRequest,
    ) -> anyhow::Result<()> {
        if request.budget_contract.is_some() {
            return Ok(());
        }
        let Some(remote) = self
            .remote
            .as_ref()
            .filter(|remote| remote.accounting_id.starts_with("team-budget:"))
        else {
            return Ok(());
        };
        let total = remote
            .grant
            .max_total_tokens
            .ok_or_else(|| anyhow::anyhow!("team token allocation is missing"))?;
        let (input, allocated_output) = team_token_allocation(total)?;
        let configured_output = u64::from(
            request
                .output_token_cap
                .ok_or_else(|| anyhow::anyhow!("team request has no output token cap"))?,
        );
        anyhow::ensure!(
            configured_output <= allocated_output,
            "team request output token cap exceeds its host allocation"
        );
        let durable = self
            .durable
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("team budget durable accounting is required"))?;

        let mut remaining = total;
        for binding in &durable.scopes {
            let scope = durable
                .store
                .get_accounting_scope(&binding.identity)
                .await?
                .ok_or(AccountingError::Missing)?;
            if scope.generation != binding.generation {
                return Err(AccountingError::Conflict.into());
            }
            if let Some(limit) = scope.limits.tokens {
                let available = limit
                    .saturating_sub(scope.settled_tokens.saturating_add(scope.reserved_tokens));
                remaining = remaining.min(available);
            }
        }
        let output = configured_output.min(remaining.saturating_sub(input));
        anyhow::ensure!(
            output > 0,
            "team token grant has no remaining output allowance"
        );
        request.output_token_cap = Some(u32::try_from(output)?);
        Ok(())
    }

    /// The trusted host calls this; the read-only kernel only exposes the budget handle.
    pub(crate) async fn reserve_remote(
        &self,
        requested: &ThreadBudgets,
    ) -> anyhow::Result<RemoteBudgetReservation> {
        let mut reservation = self.reserve_remote_local(requested)?;
        if let Some(durable) = &self.durable {
            let result = async {
                // Narrow the process-local offer with authoritative current balances.
                for binding in &durable.scopes {
                    let scope = durable
                        .store
                        .get_accounting_scope(&binding.identity)
                        .await?
                        .ok_or(AccountingError::Missing)?;
                    if scope.generation != binding.generation {
                        return Err(AccountingError::Conflict.into());
                    }
                    if let Some(limit) = scope.limits.cost_usd {
                        let available =
                            (limit - scope.settled_cost_usd - scope.reserved_cost_usd).max(0.0);
                        reservation.grant.max_total_cost_usd = Some(
                            reservation
                                .grant
                                .max_total_cost_usd
                                .map_or(available, |v| v.min(available)),
                        );
                    }
                    if let Some(limit) = scope.limits.tokens {
                        let available = limit.saturating_sub(
                            scope.settled_tokens.saturating_add(scope.reserved_tokens),
                        );
                        reservation.grant.max_total_tokens = Some(
                            reservation
                                .grant
                                .max_total_tokens
                                .map_or(available, |v| v.min(available)),
                        );
                    }
                }
                reservation.grant.validate()?;
                let identity = CallIdentity {
                    owner: durable.owner.clone(),
                    run_id: self.usage_id.clone(),
                    call_id: reservation.id.clone(),
                    attempt: 1,
                };
                durable
                    .store
                    .admit_accounting_call(&CallAdmission {
                        identity: identity.clone(),
                        model: "remote-delegation".into(),
                        scopes: durable.scopes.clone(),
                        reserved_cost_usd: reservation.grant.max_total_cost_usd,
                        reserved_tokens: reservation.grant.max_total_tokens,
                        source_reservation: durable.source_reservation.clone(),
                    })
                    .await?;
                Ok::<_, anyhow::Error>(DurableCall {
                    store: durable.store.clone(),
                    identity,
                    bounded_image_reservation: None,
                })
            }
            .await;
            match result {
                Ok(call) => {
                    let mut inner = self
                        .tracker
                        .inner
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
                    inner
                        .remote_reservations
                        .get_mut(&reservation.id)
                        .ok_or(AccountingError::Missing)?
                        .grant = reservation.grant.clone();
                    reservation.durable = Some(call);
                }
                Err(error) => {
                    reservation.release_confirmed_local("undispatched")?;
                    return Err(error);
                }
            }
        }
        Ok(reservation)
    }
}
impl RemoteBudgetReservation {
    pub(crate) fn send_gate(&self, cancellation: tokio_util::sync::CancellationToken) -> RemoteSendGate {
        RemoteSendGate { reservation: self.clone(), cancellation, disposition: Arc::default() }
    }

    pub(crate) fn bind_child(&self, thread_id: &str) -> anyhow::Result<()> {
        let mut inner = self.tracker.inner.lock().map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?;
        let lease = inner.remote_reservations.get_mut(&self.id).ok_or(AccountingError::Missing)?;
        anyhow::ensure!(lease.child_thread_id.is_none() && thread_id != lease.usage_id, "Remote reservation scope conflict");
        lease.child_thread_id = Some(thread_id.to_owned());
        let root = lease.usage_id.clone();
        inner.contributors.insert((root, thread_id.to_owned()), "remote_thread");
        Ok(())
    }

    /// Bind before peer dispatch. The existing complete contract digest includes
    /// source, target and child identities and every granted restriction.
    pub(crate) async fn bind_contract(&self, digest: String) -> anyhow::Result<()> {
        if let Some(call) = &self.durable {
            call.store
                .bind_accounting_delegation(
                    &crate::uar::persistence::accounting::AccountingDelegation {
                        contract_digest: digest,
                        source: call.identity.clone(),
                    },
                )
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn record_cumulative(&self, receipt: UarUsageReceipt) -> anyhow::Result<()> {
        let result = async {
            self.record_cumulative_local(receipt.clone())?;
            if let Some(call) = &self.durable {
                call.usage(Some(receipt.cost_usd), receipt.total_tokens, false).await?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            // A later cleanup path cannot turn a stale/default receipt into a
            // confirmed final cost after any counter or persistence failure.
            self.unresolved
                .store(true, std::sync::atomic::Ordering::Release);
        }
        result
    }
    pub(crate) async fn release_undispatched(&self) -> anyhow::Result<()> {
        self.release("undispatched").await
    }

    pub(crate) async fn release_confirmed(&self) -> anyhow::Result<()> {
        self.release("confirmed_terminal").await
    }

    async fn release(&self, disposition: &'static str) -> anyhow::Result<()> {
        if self.is_released() {
            return Ok(());
        }
        // A local grant has the same receipt requirement as a durable grant.
        if self.unresolved.load(std::sync::atomic::Ordering::Acquire) {
            return Err(AccountingError::Unresolved.into());
        }
        if let Some(call) = &self.durable {
            let used = self
                .tracker
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("Cost budget ledger is unavailable"))?
                .remote_reservations
                .get(&self.id)
                .ok_or(AccountingError::Missing)?
                .used
                .clone();
            call.usage(Some(used.cost_usd), used.total_tokens, true)
                .await?;
        }
        self.release_confirmed_local(disposition)
    }
}
