use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{Mutex, OnceCell};
use uuid::Uuid;

use crate::uar::persistence::PersistenceLayer;
use crate::uar::persistence::tool_admission::{ToolAdmissionEvidence, ToolAdmissionEvidenceState};

use super::{
    AdmittedToolInvocation, HostAdmissionPreparation, HostToolAdmissionPort,
    PreparedToolInvocation, ToolAdmissionContext, ToolAdmissionRuntime, ToolExecutionKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionCancellationReason {
    Cancelled,
    Invalidated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionCancellationOutcome {
    Cancelled,
    AlreadyClaimed,
    AlreadyTerminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionTerminalOutcome {
    Succeeded,
    Failed,
    ApplicationFailed,
    TransportFailed,
    OutcomeUnknown,
}

impl From<crate::mcp::outcome::ToolOutcome> for AdmissionTerminalOutcome {
    fn from(outcome: crate::mcp::outcome::ToolOutcome) -> Self {
        use crate::mcp::outcome::ToolOutcome;
        match outcome {
            ToolOutcome::Succeeded => Self::Succeeded,
            ToolOutcome::ApplicationFailed => Self::ApplicationFailed,
            ToolOutcome::TransportFailed => Self::TransportFailed,
            ToolOutcome::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveState {
    AwaitingApproval,
    NativeClaimWithheld,
    Claimed,
    NativeClaimed,
    ClaimedUnknownUnrecorded,
    ClaimedUnknown,
    Terminal,
    Cancelled,
}

#[derive(Debug)]
pub(super) struct AdmissionLifecycle {
    persistence: Option<Arc<dyn PersistenceLayer>>,
    ephemeral_evidence: Mutex<Vec<ToolAdmissionEvidence>>,
    reconciled: OnceCell<()>,
    invocations: Mutex<HashMap<String, Arc<Mutex<LiveState>>>>,
    cancellation_watchers: StdMutex<HashMap<String, tokio_util::sync::CancellationToken>>,
}

impl AdmissionLifecycle {
    pub(super) fn new(persistence: Option<Arc<dyn PersistenceLayer>>) -> Self {
        Self {
            persistence,
            ephemeral_evidence: Mutex::new(Vec::new()),
            reconciled: OnceCell::new(),
            invocations: Mutex::new(HashMap::new()),
            cancellation_watchers: StdMutex::new(HashMap::new()),
        }
    }

    pub(super) fn ephemeral() -> Self {
        Self::new(None)
    }

    async fn save_evidence(
        &self,
        evidence: &ToolAdmissionEvidence,
    ) -> anyhow::Result<ToolAdmissionEvidence> {
        if let Some(persistence) = &self.persistence {
            return persistence.save_tool_admission_evidence(evidence).await;
        }
        evidence.validate()?;
        let mut records = self.ephemeral_evidence.lock().await;
        if let Some(stored) = records.iter().find(|stored| {
            stored.invocation_id == evidence.invocation_id && stored.state == evidence.state
        }) {
            anyhow::ensure!(stored == evidence, "Conflicting tool admission evidence");
            return Ok(stored.clone());
        }
        records.push(evidence.clone());
        Ok(evidence.clone())
    }

    async fn list_evidence(&self, owner_id: &str) -> anyhow::Result<Vec<ToolAdmissionEvidence>> {
        if let Some(persistence) = &self.persistence {
            return persistence.list_tool_admission_evidence(owner_id).await;
        }
        Ok(self
            .ephemeral_evidence
            .lock()
            .await
            .iter()
            .filter(|evidence| evidence.owner_id == owner_id)
            .cloned()
            .collect())
    }

    async fn cell(&self, invocation_id: &str, initial: LiveState) -> Arc<Mutex<LiveState>> {
        let mut invocations = self.invocations.lock().await;
        Arc::clone(
            invocations
                .entry(invocation_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(initial))),
        )
    }

    fn stop_watching(&self, invocation_id: &str) {
        let watcher = self
            .cancellation_watchers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(invocation_id);
        if let Some(watcher) = watcher {
            watcher.cancel();
        }
    }

    pub(super) async fn reconcile(&self, context: &ToolAdmissionContext) -> anyhow::Result<()> {
        self.reconciled
            .get_or_try_init(|| async {
                let history = self.list_evidence(&context.owner_id).await?;
                let mut latest = HashMap::<String, ToolAdmissionEvidence>::new();
                for evidence in history {
                    latest.insert(evidence.invocation_id.clone(), evidence);
                }
                for evidence in latest.into_values().filter(|evidence| {
                    !evidence.state.is_terminal()
                        && (evidence.runtime_epoch != context.runtime_epoch
                            || (evidence.root_run_id == context.root_run_id
                                && evidence.host_epoch != context.host.host_epoch))
                }) {
                    let state = match evidence.state {
                        ToolAdmissionEvidenceState::AwaitingApproval => {
                            ToolAdmissionEvidenceState::Interrupted
                        }
                        ToolAdmissionEvidenceState::ClaimIntent => {
                            ToolAdmissionEvidenceState::OutcomeUnknown
                        }
                        _ => continue,
                    };
                    self.save_evidence(&evidence.next(state)).await?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    pub(super) async fn record_prepared(
        &self,
        invocation: &PreparedToolInvocation,
        preparation: &HostAdmissionPreparation,
    ) -> anyhow::Result<()> {
        let cell = self
            .cell(&invocation.invocation_id, LiveState::AwaitingApproval)
            .await;
        let state = cell.lock().await;
        anyhow::ensure!(
            *state == LiveState::AwaitingApproval,
            "Tool invocation is no longer pending"
        );
        let evidence_state =
            if preparation.host_disposition == super::HostAdmissionDisposition::Deny {
                ToolAdmissionEvidenceState::Denied
            } else {
                ToolAdmissionEvidenceState::AwaitingApproval
            };
        self.save_evidence(&ToolAdmissionEvidence::new(
            invocation,
            &preparation.admission_id,
            evidence_state,
        ))
        .await?;
        if evidence_state.is_terminal() {
            drop(state);
            *cell.lock().await = LiveState::Terminal;
        }
        Ok(())
    }

    pub(super) async fn reject(
        &self,
        invocation: &PreparedToolInvocation,
        admission_id: &str,
    ) -> anyhow::Result<()> {
        let cell = self
            .cell(&invocation.invocation_id, LiveState::AwaitingApproval)
            .await;
        let mut state = cell.lock().await;
        if *state == LiveState::Terminal {
            drop(state);
            self.stop_watching(&invocation.invocation_id);
            return Ok(());
        }
        anyhow::ensure!(
            *state == LiveState::AwaitingApproval,
            "Tool invocation cannot be denied from its current state"
        );
        self.save_evidence(&ToolAdmissionEvidence::new(
            invocation,
            admission_id,
            ToolAdmissionEvidenceState::Denied,
        ))
        .await?;
        *state = LiveState::Terminal;
        drop(state);
        self.stop_watching(&invocation.invocation_id);
        Ok(())
    }

    pub(super) async fn claim(
        &self,
        admitted: &AdmittedToolInvocation,
        runtime: &ToolAdmissionRuntime,
    ) -> anyhow::Result<()> {
        let host = runtime.host.as_ref();
        let invocation = admitted.prepared.as_ref();
        invocation.validate_authority_envelope()?;
        let cell = self
            .cell(&invocation.invocation_id, LiveState::AwaitingApproval)
            .await;
        let mut state = cell.lock().await;
        anyhow::ensure!(
            *state == LiveState::AwaitingApproval,
            "Tool invocation cannot be claimed from its current state"
        );
        self.save_evidence(&ToolAdmissionEvidence::new(
            invocation,
            &admitted.host_receipt.admission_id,
            ToolAdmissionEvidenceState::ClaimIntent,
        ))
        .await?;
        *state = LiveState::Claimed;
        if invocation.execution_kind == ToolExecutionKind::RuntimeNative {
            let consumption = runtime.release_arguments(|| host.consume_native(admitted)).await.and_then(|receipt| {
                anyhow::ensure!(
                    receipt == admitted.host_receipt,
                    "Native claim acknowledgment changed the admission receipt"
                );
                Ok(())
            });
            if let Err(error) = consumption {
                let withheld = error.is::<super::ArgumentsWithheld>() && error.is::<super::KnowledgeBlocked>();
                if withheld {
                    // The host's consume callback was never invoked. Its exact unused approval
                    // can still be cancelled and the durable claim intent settled.
                    *state = LiveState::NativeClaimWithheld;
                }
                drop(state);
                let cancellation = self.cancel(host, invocation, &admitted.host_receipt.admission_id,
                    AdmissionCancellationReason::Invalidated).await;
                return match cancellation {
                    Ok(AdmissionCancellationOutcome::Cancelled) if withheld => Err(super::KnowledgeBlocked.into()),
                    Ok(AdmissionCancellationOutcome::Cancelled) => Err(error),
                    _ => Err(runtime.unknown_outcome()),
                };
            }
            *state = LiveState::NativeClaimed;
        }
        Ok(())
    }

    pub(super) async fn finish(
        &self,
        admitted: &AdmittedToolInvocation,
        outcome: AdmissionTerminalOutcome,
    ) -> anyhow::Result<()> {
        let invocation = admitted.prepared.as_ref();
        let cell = self
            .cell(&invocation.invocation_id, LiveState::AwaitingApproval)
            .await;
        let mut state = cell.lock().await;
        if *state == LiveState::ClaimedUnknown && outcome == AdmissionTerminalOutcome::OutcomeUnknown
        {
            return Ok(());
        }
        anyhow::ensure!(
            matches!(
                *state,
                LiveState::Claimed
                    | LiveState::NativeClaimed
                    | LiveState::ClaimedUnknownUnrecorded
                    | LiveState::ClaimedUnknown
            ),
            "Tool invocation was not claimed"
        );
        self.save_evidence(&ToolAdmissionEvidence::new(
            invocation,
            &admitted.host_receipt.admission_id,
            match outcome {
                AdmissionTerminalOutcome::Succeeded => ToolAdmissionEvidenceState::Succeeded,
                AdmissionTerminalOutcome::Failed => ToolAdmissionEvidenceState::Failed,
                AdmissionTerminalOutcome::ApplicationFailed => ToolAdmissionEvidenceState::ApplicationFailed,
                AdmissionTerminalOutcome::TransportFailed => ToolAdmissionEvidenceState::TransportFailed,
                AdmissionTerminalOutcome::OutcomeUnknown => ToolAdmissionEvidenceState::OutcomeUnknown,
            },
        ))
        .await?;
        *state = if outcome == AdmissionTerminalOutcome::OutcomeUnknown {
            LiveState::ClaimedUnknown
        } else {
            LiveState::Terminal
        };
        drop(state);
        self.stop_watching(&invocation.invocation_id);
        Ok(())
    }

    /// An exact dispatch refusal can settle an unused claim. Serialize with
    /// cancellation so an earlier terminal/uncertain receipt is preserved.
    pub(super) async fn retire_undispatched(
        &self, host: &dyn HostToolAdmissionPort, admitted: &AdmittedToolInvocation,
    ) -> anyhow::Result<()> {
        let invocation = admitted.prepared.as_ref();
        let id = &admitted.host_receipt.admission_id;
        let cell = self.cell(&invocation.invocation_id, LiveState::AwaitingApproval).await;
        let mut state = cell.lock().await;
        if *state == LiveState::Cancelled { return Ok(()); }
        anyhow::ensure!(matches!(*state, LiveState::NativeClaimed | LiveState::Claimed),
            "Existing invocation outcome cannot be replaced by a dispatch refusal");
        *state = LiveState::ClaimedUnknownUnrecorded;
        let confirmed = match invocation.execution_kind {
            ToolExecutionKind::RuntimeNative =>
                host.finish(invocation, id, AdmissionTerminalOutcome::TransportFailed).await.is_ok(),
            ToolExecutionKind::HostMcp => matches!(host.cancel(invocation, id, AdmissionCancellationReason::Invalidated).await,
                Ok(AdmissionCancellationOutcome::Cancelled)),
        };
        let evidence = if confirmed { ToolAdmissionEvidenceState::TransportFailed } else { ToolAdmissionEvidenceState::OutcomeUnknown };
        self.save_evidence(&ToolAdmissionEvidence::new(invocation, id, evidence)).await?;
        *state = if confirmed { LiveState::Terminal } else { LiveState::ClaimedUnknown };
        drop(state);
        self.stop_watching(&invocation.invocation_id);
        anyhow::ensure!(confirmed, "Undispatched admission release is unconfirmed");
        Ok(())
    }

    pub(super) async fn cancel(
        &self,
        host: &dyn HostToolAdmissionPort,
        invocation: &PreparedToolInvocation,
        admission_id: &str,
        reason: AdmissionCancellationReason,
    ) -> anyhow::Result<AdmissionCancellationOutcome> {
        let cell = self
            .cell(&invocation.invocation_id, LiveState::AwaitingApproval)
            .await;
        let mut state = cell.lock().await;
        match *state {
            LiveState::ClaimedUnknown | LiveState::ClaimedUnknownUnrecorded => {
                drop(state);
                self.stop_watching(&invocation.invocation_id);
                return Ok(AdmissionCancellationOutcome::AlreadyClaimed);
            }
            LiveState::Terminal | LiveState::Cancelled => {
                drop(state);
                self.stop_watching(&invocation.invocation_id);
                return Ok(AdmissionCancellationOutcome::AlreadyTerminal);
            }
            LiveState::AwaitingApproval | LiveState::NativeClaimWithheld | LiveState::Claimed | LiveState::NativeClaimed => {}
        }
        let acknowledged_native = *state == LiveState::NativeClaimed;
        let standalone_mcp_claim = invocation.execution_kind == ToolExecutionKind::HostMcp
            && invocation.host_epoch == format!("standalone:{}", invocation.runtime_epoch);
        let cancellation = if matches!(*state, LiveState::Claimed | LiveState::NativeClaimed)
            && (standalone_mcp_claim
                || invocation.admission_owner
                    == crate::uar::persistence::tool_admission::AdmissionOwner::UarRuntime)
        {
            // A claimed runtime control or standalone MCP call may already
            // have taken effect. Local admission cancellation cannot settle it.
            Ok(AdmissionCancellationOutcome::AlreadyClaimed)
        } else {
            host.cancel(invocation, admission_id, reason).await
        };
        // A consumed native acknowledgment cannot be rolled back. A lost cancel
        // response likewise leaves the durable intent unresolved, never reusable.
        let outcome = if acknowledged_native {
            AdmissionCancellationOutcome::AlreadyClaimed
        } else {
            cancellation
                .as_ref()
                .copied()
                .unwrap_or(AdmissionCancellationOutcome::AlreadyClaimed)
        };
        let evidence_state = match outcome {
            AdmissionCancellationOutcome::Cancelled => match reason {
                AdmissionCancellationReason::Cancelled => ToolAdmissionEvidenceState::Cancelled,
                AdmissionCancellationReason::Invalidated => ToolAdmissionEvidenceState::Invalidated,
            },
            AdmissionCancellationOutcome::AlreadyClaimed
            | AdmissionCancellationOutcome::AlreadyTerminal => {
                ToolAdmissionEvidenceState::OutcomeUnknown
            }
        };
        *state = LiveState::ClaimedUnknownUnrecorded;
        self.save_evidence(&ToolAdmissionEvidence::new(
            invocation,
            admission_id,
            evidence_state,
        ))
        .await?;
        *state = if outcome == AdmissionCancellationOutcome::Cancelled {
            LiveState::Cancelled
        } else {
            LiveState::ClaimedUnknown
        };
        let outcome = cancellation.map(|_| outcome)?;
        drop(state);
        self.stop_watching(&invocation.invocation_id);
        Ok(outcome)
    }

    pub(super) fn watch_cancellation(
        self: &Arc<Self>,
        host: Arc<dyn HostToolAdmissionPort>,
        invocation: Arc<PreparedToolInvocation>,
        admission_id: String,
        cancellation: tokio_util::sync::CancellationToken,
        scope: crate::uar::runtime::lifecycle::ResourceScope,
    ) -> Result<(), crate::uar::runtime::lifecycle::AdmissionClosed> {
        let settled = tokio_util::sync::CancellationToken::new();
        let invocation_id = invocation.invocation_id.clone();
        if let Some(previous) = self
            .cancellation_watchers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(invocation_id.clone(), settled.clone())
        {
            previous.cancel();
        }
        let lifecycle = Arc::clone(self);
        scope.spawn("tool-admission-cancellation", async move {
            let result = tokio::select! {
                _ = settled.cancelled() => Ok(()),
                _ = cancellation.cancelled() => lifecycle
                    .cancel(
                        host.as_ref(),
                        invocation.as_ref(),
                        &admission_id,
                        AdmissionCancellationReason::Cancelled,
                    )
                    .await
                    .map(|_| ()),
            };
            lifecycle.stop_watching(&invocation_id);
            result.map_err(|error| {
                anyhow::anyhow!(
                    "tool admission cancellation receipt could not be recorded for {invocation_id}: {error:#}"
                )
            })
        })
    }
}

impl ToolAdmissionEvidence {
    fn new(
        invocation: &PreparedToolInvocation,
        admission_id: &str,
        state: ToolAdmissionEvidenceState,
    ) -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            evidence_id: Uuid::new_v4().to_string(),
            owner_id: invocation.owner_id.clone(),
            root_run_id: invocation.root_run_id.clone(),
            run_id: invocation.executing_run_id.clone(),
            invocation_id: invocation.invocation_id.clone(),
            admission_id: admission_id.to_owned(),
            tool_name: invocation.provider_tool_name.clone(),
            admission_owner: invocation.admission_owner,
            runtime_epoch: invocation.runtime_epoch.clone(),
            host_epoch: invocation.host_epoch.clone(),
            state,
            skill_dispatch: state.settled_dispatch(invocation.skill_dispatch.get()),
            occurred_at: chrono::Utc::now(),
        }
    }

    fn next(&self, state: ToolAdmissionEvidenceState) -> Self {
        Self {
            evidence_id: Uuid::new_v4().to_string(),
            state,
            skill_dispatch: state.settled_dispatch(self.skill_dispatch.as_ref()),
            occurred_at: chrono::Utc::now(),
            ..self.clone()
        }
    }
}

impl ToolAdmissionRuntime {
    /// Persist claim intent before any native, MCP, or delegated side effect.
    pub async fn claim(&self, admitted: &AdmittedToolInvocation) -> anyhow::Result<()> {
        let invocation = admitted.prepared.as_ref();
        invocation.validate_authority_envelope()?;
        anyhow::ensure!(
            !self.cancellation.is_cancelled(),
            "Tool invocation was cancelled before claim"
        );
        for revalidator in &self.claim_revalidators {
            revalidator.revalidate_invocation(admitted).await?;
        }
        let refresh = self.release_arguments(|| async {
            let refreshed = self.host.revalidate_claim(admitted).await?;
            anyhow::ensure!(refreshed == admitted.host_receipt, "Host claim revalidation changed the admission receipt");
            Ok(())
        }).await;
        match refresh {
            Err(error) if (error.is::<super::ArgumentsWithheld>() && error.is::<super::KnowledgeBlocked>())
                || error.is::<super::ArgumentsHandoffUnconfirmed>() => {
                return match self.cancel(invocation, &admitted.host_receipt.admission_id, AdmissionCancellationReason::Invalidated).await {
                    Ok(AdmissionCancellationOutcome::Cancelled) if error.is::<super::ArgumentsWithheld>() => Err(super::KnowledgeBlocked.into()),
                    Ok(AdmissionCancellationOutcome::Cancelled) => Err(error),
                    _ => Err(self.unknown_outcome()),
                };
            }
            result => result?,
        }
        let governance_is_active = self
            .governance_gate
            .as_ref()
            .map_or(self.governance_engine.is_some(), |gate| {
                gate.effective_enabled()
            });
        if governance_is_active {
            let engine = self
                .governance_engine
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Governed tool claim has no Cedar policy engine"))?;
            anyhow::ensure!(
                engine.policy_revision().await == invocation.governance_policy_revision,
                "Governance policy changed before tool claim"
            );
            let allowed = engine
                .is_tool_allowed(&invocation.principal_id, &invocation.provider_tool_name)
                .await;
            anyhow::ensure!(
                engine.policy_revision().await == invocation.governance_policy_revision,
                "Governance policy changed during tool claim"
            );
            anyhow::ensure!(allowed, "Current governance policy denies the tool claim");
        } else {
            anyhow::ensure!(
                invocation.root_run_id == invocation.executing_run_id
                    && !admitted.host_receipt.managed_mcp_metadata,
                "Governance bypass is restricted to an unmanaged standalone root"
            );
        }
        anyhow::ensure!(
            !self.cancellation.is_cancelled(),
            "Tool invocation was cancelled during claim revalidation"
        );
        self.lifecycle.claim(admitted, self).await
    }

    /// Persist the terminal receipt after execution. A missing receipt leaves a
    /// durable claim that reconciles to outcome-unknown after restart.
    pub async fn finish(
        &self,
        admitted: &AdmittedToolInvocation,
        succeeded: bool,
    ) -> anyhow::Result<()> {
        self.finish_outcome(
            admitted,
            if succeeded {
                AdmissionTerminalOutcome::Succeeded
            } else {
                AdmissionTerminalOutcome::Failed
            },
        )
        .await
    }

    /// Persist truthful execution certainty; unknown claims remain held.
    pub async fn finish_outcome(
        &self,
        admitted: &AdmittedToolInvocation,
        outcome: AdmissionTerminalOutcome,
    ) -> anyhow::Result<()> {
        if outcome == AdmissionTerminalOutcome::OutcomeUnknown {
            for guard in &self.claim_revalidators { guard.observe_unknown_outcome(); }
        }
        self.lifecycle.finish(admitted, outcome).await?;
        self.host
            .finish(
                admitted.prepared.as_ref(),
                &admitted.host_receipt.admission_id,
                outcome,
            )
            .await
    }

    /// Cancel an exact unclaimed invocation in both UAR and the paired host.
    pub async fn cancel(
        &self,
        invocation: &PreparedToolInvocation,
        admission_id: &str,
        reason: AdmissionCancellationReason,
    ) -> anyhow::Result<AdmissionCancellationOutcome> {
        self.lifecycle
            .cancel(self.host.as_ref(), invocation, admission_id, reason)
            .await
    }

    pub(super) async fn reject(
        &self,
        invocation: &PreparedToolInvocation,
        admission_id: &str,
    ) -> anyhow::Result<()> {
        self.lifecycle.reject(invocation, admission_id).await
    }
}

impl Drop for ToolAdmissionRuntime {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}
