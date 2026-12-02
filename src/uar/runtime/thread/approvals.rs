//! Trusted root approval channels. A child can request a decision through a
//! captured channel, but cannot choose its root, resolve it, or approve itself.

#[path = "approvals/records.rs"]
mod records;
pub(crate) mod recovery;
use records::ApprovalLedger;
use crate::uar::persistence::approval_decisions::{ApprovalRecord, ApprovalState};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio_util::sync::CancellationToken;
use serde::Serialize;

use crate::uar::domain::events::{NormalizedEvent, RuntimeEventSink};

/// Resolution is separate from a queued request's lifetime.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApprovalOutcome {
    Approved,
    Rejected,
    Cancelled,
    TimedOut,
    ChannelClosed,
}

struct PendingApproval {
    action_key: String,
    snapshot: PendingApprovalSnapshot,
    caller_cancellation: CancellationToken,
    record: ApprovalRecord,
    legacy_root_request: bool,
    reply: oneshot::Sender<bool>,
}

/// Safe, owner-scoped projection of the one live approval waiter.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingApprovalSnapshot {
    pub version: u32,
    pub root_run_id: String,
    pub approval_id: String,
    pub issuer_id: String,
    pub challenge_id: String,
    pub admission_id: Option<String>,
    pub admission_owner: crate::uar::persistence::tool_admission::AdmissionOwner,
    /// Decision routing is distinct from the tool's effect admission ownership.
    pub decision_owner: crate::uar::persistence::tool_admission::AdmissionOwner,
    pub call_index: usize,
    pub tool_call_id: String,
    pub name: String,
    pub arguments_json: String,
    pub risk_reason: String,
}

struct RootLane {
    run_id: String,
    owner_id: String,
    events: Arc<dyn RuntimeEventSink>,
    cancellation: CancellationToken,
    explicitly_cancelled: std::sync::atomic::AtomicBool,
    serial: AsyncMutex<()>,
    resolution: AsyncMutex<()>,
    action_decisions: Arc<ActionDecisions>,
    owner_key: String,
    workspace_id: Option<String>,
    ledger: Arc<ApprovalLedger>,
    pending: Mutex<Option<PendingApproval>>,
    recovery: std::sync::OnceLock<recovery::ApprovalRecoveryHost>,
    cleanup: Mutex<HashMap<String, recovery::PendingAdmissionCleanup>>,
}

/// Host-only resolver index. Weak entries do not retain completed run emitters.
#[derive(Clone)]
pub(crate) struct ApprovalBroker {
    roots: Arc<Mutex<HashMap<String, Weak<RootLane>>>>,
    ledger: Arc<ApprovalLedger>,
}

impl ApprovalBroker {
    /// Register once for a new host-allocated root run. Descendants inherit the
    /// returned channel rather than registering another root under that ID.
    #[cfg(test)]
    pub(crate) fn register(
        &self,
        run_id: String,
        owner_id: String,
        events: Arc<dyn RuntimeEventSink>,
        cancellation: CancellationToken,
    ) -> anyhow::Result<RootApprovalChannel> {
        let owner_key = format!("v1:s:{}:{}", owner_id.len(), owner_id);
        self.register_scoped(run_id, owner_id, owner_key, None, events, cancellation)
    }

    pub(crate) fn register_scoped(
        &self, run_id: String, owner_id: String, owner_key: String, workspace_id: Option<String>,
        events: Arc<dyn RuntimeEventSink>, cancellation: CancellationToken,
    ) -> anyhow::Result<RootApprovalChannel> {
        let mut roots = self
            .roots
            .lock()
            .map_err(|_| anyhow::anyhow!("Approval index unavailable"))?;
        roots.retain(|_, root| root.strong_count() > 0);
        if roots.get(&run_id).and_then(Weak::upgrade).is_some() {
            anyhow::bail!("Root approval channel already registered");
        }
        let lane = Arc::new(RootLane {
            run_id: run_id.clone(),
            owner_id,
            events,
            cancellation,
            explicitly_cancelled: std::sync::atomic::AtomicBool::new(false),
            serial: AsyncMutex::new(()),
            resolution: AsyncMutex::new(()),
            action_decisions: Arc::new(ActionDecisions::default()),
            owner_key, workspace_id, ledger: Arc::clone(&self.ledger),
            pending: Mutex::new(None),
            recovery: std::sync::OnceLock::new(),
            cleanup: Mutex::new(HashMap::new()),
        });
        roots.insert(run_id, Arc::downgrade(&lane));
        Ok(RootApprovalChannel {
            lane,
            legacy_root_request: true,
        })
    }

    /// Exact-ID convenience for broker scenarios; decisions still use the
    /// serialized durable resolver rather than bypassing the approval ledger.
    #[cfg(test)]
    pub(crate) async fn resolve(&self, run_id: &str, approval_id: Option<&str>, approved: bool) -> bool {
        let Some(approval_id) = approval_id.filter(|id| !id.trim().is_empty()) else { return false; };
        self.resolve_record(run_id, Some(approval_id), approved)
            .await
            .ok()
            .flatten()
            .is_some_and(|(_, delivered)| delivered)
    }

    pub(crate) fn pending(
        &self,
        owner_id: &str,
        run_id: &str,
    ) -> Option<PendingApprovalSnapshot> {
        let lane = self
            .roots
            .lock()
            .ok()
            .and_then(|roots| roots.get(run_id).and_then(Weak::upgrade))?;
        if lane.owner_id != owner_id || lane.cancellation.is_cancelled() {
            return None;
        }
        lane.pending
            .lock()
            .ok()
            .and_then(|pending| pending.as_ref()
                .filter(|request| !request.caller_cancellation.is_cancelled() && !request.reply.is_closed())
                .map(|pending| pending.snapshot.clone()))
    }
}

/// A request-only capability bound to one root emitter and cancellation token.
/// It has no deserializer or reference to the host's resolution API.
#[derive(Clone)]
pub(crate) struct RootApprovalChannel {
    lane: Arc<RootLane>,
    // Retained as legacy root provenance; resolution still requires the exact
    // opaque approval ID for both root and descendant requests.
    legacy_root_request: bool,
}

/// Each root has independent action slots. Denial and the trusted adapter's
/// dispatch commitment share a slot. External work settles after release.
#[derive(Default, Debug)]
struct ActionDecisions(Mutex<HashMap<String, Arc<AsyncMutex<ActionDecision>>>>);

#[derive(Default, Debug)]
struct ActionDecision {
    denied: bool,
    unconfirmed_denials: HashSet<String>,
    committed_invocations: HashSet<String>,
}

impl ActionDecision {
    fn blocked(&self) -> bool { self.denied || !self.unconfirmed_denials.is_empty() }
}

impl ActionDecisions {
    fn slot(&self, key: &str) -> Arc<AsyncMutex<ActionDecision>> {
        // The map stores only lock identities. No user or async code runs while editing it.
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key.to_owned()).or_default().clone()
    }
}

#[derive(Debug)]
struct RootActionGuard {
    root: String,
    decisions: Arc<ActionDecisions>,
}

struct RootActionLease {
    decision: tokio::sync::OwnedMutexGuard<ActionDecision>,
    invocation_id: String,
}

impl super::super::tool_admission::DispatchLease for RootActionLease {
    fn commit(&mut self) {
        self.decision.committed_invocations.insert(self.invocation_id.clone());
    }
}

#[async_trait::async_trait]
impl super::super::tool_admission::ClaimRevalidator for RootActionGuard {
    async fn revalidate(&self) -> anyhow::Result<()> { Ok(()) }

    async fn observe_host_denial(&self, call: &super::super::tool_admission::PreparedToolInvocation) {
        if self.root == call.root_run_id {
            self.decisions.slot(&RootApprovalChannel::action_key(call)).lock().await.denied = true;
        }
    }

    async fn prepare_invocation(&self, call: &super::super::tool_admission::PreparedToolInvocation) -> anyhow::Result<bool> {
        anyhow::ensure!(self.root == call.root_run_id
            && !self.decisions.slot(&RootApprovalChannel::action_key(call)).lock().await.blocked(),
            "This action is denied for this run");
        Ok(false)
    }

    async fn revalidate_invocation(&self, call: &super::super::tool_admission::AdmittedToolInvocation) -> anyhow::Result<()> {
        self.prepare_invocation(&call.prepared).await?;
        Ok(())
    }

    async fn begin_dispatch(&self, call: &super::super::tool_admission::PreparedToolInvocation)
        -> anyhow::Result<Option<Box<dyn super::super::tool_admission::DispatchLease>>>
    {
        anyhow::ensure!(self.root == call.root_run_id, "Tool dispatch root mismatch");
        let decision = self.decisions.slot(&RootApprovalChannel::action_key(call)).lock_owned().await;
        anyhow::ensure!(!decision.committed_invocations.contains(&call.invocation_id), "Tool dispatch already committed");
        anyhow::ensure!(!decision.blocked(), super::super::tool_admission::DispatchDenied);
        Ok(Some(Box::new(RootActionLease { decision, invocation_id: call.invocation_id.clone() })))
    }
}

impl RootApprovalChannel {
    /// Identity only; this does not expose the human-resolution capability.
    pub(crate) fn root_run_id(&self) -> &str { &self.lane.run_id }

    pub(crate) fn claim_guard(&self) -> Arc<dyn super::super::tool_admission::ClaimRevalidator> {
        Arc::new(RootActionGuard { root: self.lane.run_id.clone(), decisions: Arc::clone(&self.lane.action_decisions) })
    }

    pub(crate) fn action_key(invocation: &super::super::tool_admission::PreparedToolInvocation) -> String {
        use crate::uar::runtime::checkpoint::raw_digest;
        let identity = if invocation.execution_kind == super::super::tool_admission::ToolExecutionKind::RuntimeNative
            && invocation.mounted_server_id == "builtin"
        {
            match invocation.native_tool_name.as_str() {
                "spawn_agent" => serde_json::from_value::<super::spawn::AgentSpawnRequest>(invocation.validated_arguments.clone())
                    .ok().map(|mut request| {
                        if matches!(request.history_fork, super::spawn::HistoryForkMode::LastTurns(0)) {
                            request.history_fork = super::spawn::HistoryForkMode::None;
                        }
                        raw_digest(&request)
                    }),
                "send_agent_message" => serde_json::from_value::<super::control::SendAgentMessageRequest>(invocation.validated_arguments.clone())
                    .ok().map(|request| raw_digest(&(request.recipient_thread_id, request.content, request.trigger_turn))),
                _ => None,
            }
        } else { None };
        raw_digest(&(&invocation.execution_kind, &invocation.mounted_server_id,
            &invocation.native_tool_name, identity.as_ref().unwrap_or(&invocation.payload_revision)))
    }

    pub(crate) async fn denied_action(&self, key: &str) -> bool {
        self.lane.action_decisions.slot(key).lock().await.blocked()
    }

    pub(crate) async fn deny_action(&self, key: String) {
        self.lane.action_decisions.slot(&key).lock().await.denied = true;
    }

    /// A descendant keeps the same root queue and exact-identity contract.
    pub(crate) fn for_child(&self) -> Self {
        Self {
            lane: Arc::clone(&self.lane),
            legacy_root_request: false,
        }
    }

    /// The deadline bounds queueing, publication, and the human decision; an
    /// in-flight persistence write is allowed to settle before cancellation. A
    /// dropped gate clears its own slot synchronously before another caller
    /// acquires the queue, so cancellation cannot leave an approvable orphan.
    async fn request_with_continuation(
        &self,
        action_key: String,
        admission_id: Option<String>,
        admission_owner: crate::uar::persistence::tool_admission::AdmissionOwner,
        decision_owner: crate::uar::persistence::tool_admission::AdmissionOwner,
        call_index: usize,
        tool_call_id: String,
        name: String,
        arguments_json: String,
        risk_reason: String,
        caller_cancel: &CancellationToken,
        id: String,
        continuation: Option<crate::uar::persistence::approval_decisions::ApprovalContinuation>,
    ) -> ApprovalOutcome {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        let expires_at = Utc::now() + chrono::Duration::seconds(300);
        let _serial = tokio::select! {
            biased;
            _ = self.lane.cancellation.cancelled() => return ApprovalOutcome::Cancelled,
            _ = caller_cancel.cancelled() => return ApprovalOutcome::Cancelled,
            result = tokio::time::timeout_at(deadline, self.lane.serial.lock()) => {
                match result {
                    Ok(serial) => serial,
                    Err(_) => return ApprovalOutcome::TimedOut,
                }
            }
        };
        let created_at = Utc::now();
        let record = ApprovalRecord {
            version: 1, issuer_id: self.lane.ledger.issuer_id.clone(), challenge_id: id.clone(),
            owner_key: self.lane.owner_key.clone(), workspace_id: self.lane.workspace_id.clone(),
            root_run_id: self.lane.run_id.clone(), admission_id: admission_id.clone(), admission_owner,
            tool_call_id: tool_call_id.clone(), tool_name: name.clone(), created_at,
            expires_at, state: ApprovalState::Pending,
            decision: None, updated_at: created_at,
            continuation,
            shutdown_preserved_at: None,
        };
        // Serialize challenge creation with explicit cancellation and preserve
        // the result of a storage write already in progress.
        let created = {
            let _resolution = self.lane.resolution.lock().await;
            if self.lane.cancellation.is_cancelled() || caller_cancel.is_cancelled() {
                return ApprovalOutcome::Cancelled;
            }
            if self.denied_action(&action_key).await { return ApprovalOutcome::Rejected; }
            self.lane.ledger.create(&record).await
        };
        if created.is_err() {
            tracing::error!("Approval challenge could not be persisted");
            self.lane.finish_record(&record, ApprovalState::Interrupted).await;
            return ApprovalOutcome::ChannelClosed;
        }
        let operation = async {
            let (reply, receiver) = oneshot::channel();
            let snapshot = PendingApprovalSnapshot {
                version: 1,
                root_run_id: self.lane.run_id.clone(),
                approval_id: id.clone(),
                issuer_id: record.issuer_id.clone(),
                challenge_id: record.challenge_id.clone(),
                admission_id: admission_id.clone(),
                admission_owner,
                decision_owner,
                call_index,
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
                arguments_json: arguments_json.clone(),
                risk_reason: risk_reason.clone(),
            };
            {
                let _publication = self.lane.resolution.lock().await;
                if self.lane.cancellation.is_cancelled() || caller_cancel.is_cancelled() {
                    return ApprovalOutcome::Cancelled;
                }
                let Ok(mut pending) = self.lane.pending.lock() else {
                    return ApprovalOutcome::ChannelClosed;
                };
                if pending.is_some() {
                    return ApprovalOutcome::ChannelClosed;
                }
                *pending = Some(PendingApproval {
                    action_key, snapshot,
                    caller_cancellation: caller_cancel.clone(),
                    record: record.clone(),
                    legacy_root_request: self.legacy_root_request,
                    reply,
                });
            }
            let _pending = PendingGuard {
                lane: Arc::clone(&self.lane),
                id: id.clone(),
            };
            self.lane.publish_record(&record).await;
            // Register before publication: an immediate human response must
            // not race a yet-to-be-inserted sender.
            self.lane
                .events
                .emit(NormalizedEvent::ToolCallApprovalRequired {
                    run_id: self.lane.run_id.clone(),
                    call_index,
                    tool_call_id,
                    name,
                    arguments_json,
                    risk_reason,
                    approval_id: Some(id.clone()),
                    admission_id,
                })
                .await;
            match receiver.await {
                Ok(true) => ApprovalOutcome::Approved,
                Ok(false) => ApprovalOutcome::Rejected,
                Err(_) => ApprovalOutcome::ChannelClosed,
            }
        };
        let outcome = tokio::select! {
            biased;
            _ = self.lane.cancellation.cancelled() => ApprovalOutcome::Cancelled,
            _ = caller_cancel.cancelled() => ApprovalOutcome::Cancelled,
            result = tokio::time::timeout_at(deadline, operation) => {
                result.unwrap_or(ApprovalOutcome::TimedOut)
            }
        };
        let terminal = match outcome {
            ApprovalOutcome::Cancelled => Some(ApprovalState::Cancelled),
            ApprovalOutcome::TimedOut => Some(ApprovalState::Expired),
            ApprovalOutcome::ChannelClosed => Some(ApprovalState::Interrupted),
            _ => None,
        };
        if let Some(state) = terminal {
            let preserving = state == ApprovalState::Cancelled && self.lane.preserve_on_shutdown(&record);
            if !preserving { self.lane.finish_record(&record, state).await; }
        }
        outcome
    }
}

struct PendingGuard {
    lane: Arc<RootLane>,
    id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.lane.pending.lock()
            && pending
                .as_ref()
                .is_some_and(|request| request.snapshot.approval_id == self.id)
        {
            pending.take();
        }
    }
}

#[cfg(test)]
#[path = "approval_tests.rs"]
mod tests;
