use super::{ApprovalBroker, RootApprovalChannel, RootLane};
use crate::uar::persistence::{PersistenceLayer, approval_decisions::{ApprovalRecord, ApprovalRecordView, ApprovalState, ApprovalDecision}};
use crate::uar::domain::events::{NormalizedEvent, StatePatchOp};
use std::{collections::HashMap, sync::{Arc, Mutex}};
use chrono::Utc;
use tokio_util::sync::CancellationToken;

pub(super) struct ApprovalLedger {
    pub(super) store: Option<Arc<dyn PersistenceLayer>>,
    ephemeral: Mutex<HashMap<String, ApprovalRecord>>,
    pub(super) issuer_id: String,
}

impl Default for ApprovalBroker {
    fn default() -> Self { Self::new(None, uuid::Uuid::new_v4().to_string()) }
}

impl ApprovalBroker {
    pub(crate) fn new(store: Option<Arc<dyn PersistenceLayer>>, issuer_id: String) -> Self {
        Self {
            roots: Arc::new(Mutex::new(HashMap::new())),
            ledger: Arc::new(ApprovalLedger {
                store,
                ephemeral: Mutex::new(HashMap::new()),
                issuer_id,
            }),
        }
    }

    /// Record user cancellation in the owning lane before returning its acknowledgment.
    pub(crate) async fn cancel_explicit_root(&self, run_id: &str, token: &CancellationToken) -> anyhow::Result<()> {
        let lane = {
            let roots = self.roots.lock().map_err(|_| anyhow::anyhow!("Approval index unavailable"))?;
            let lane = roots.get(run_id).and_then(std::sync::Weak::upgrade);
            if lane.is_none() { token.cancel(); }
            lane
        };
        let Some(lane) = lane else { return Ok(()); };
        let _resolution = lane.resolution.lock().await;
        lane.explicitly_cancelled.store(true, std::sync::atomic::Ordering::Release);
        lane.cancellation.cancel();
        lane.settle_cancelled_approvals(false).await
    }

    pub(crate) async fn resolve_record(&self, run_id: &str, approval_id: Option<&str>, approved: bool) -> anyhow::Result<Option<(ApprovalRecord, bool)>> {
        // Legacy root provenance cannot authorize a run-only decision.
        if approval_id.is_none_or(|id| id.trim().is_empty()) { return Ok(None); }
        let lane = self.roots.lock().map_err(|_| anyhow::anyhow!("Approval index unavailable"))?
            .get(run_id).and_then(std::sync::Weak::upgrade);
        let Some(lane) = lane else { return Ok(None); };
        let _resolution = lane.resolution.lock().await;
        let (record, action_key) = {
            let pending = lane.pending.lock().map_err(|_| anyhow::anyhow!("Approval request unavailable"))?;
            let Some(request) = pending.as_ref() else { return Ok(None); };
            if lane.explicitly_cancelled.load(std::sync::atomic::Ordering::Acquire)
                || (approved && (lane.cancellation.is_cancelled() || request.caller_cancellation.is_cancelled() || request.reply.is_closed()))
                || request.record.expires_at <= Utc::now() ||
                !approval_id.map_or(request.legacy_root_request, |id| id == request.snapshot.approval_id) {
                return Ok(None);
            }
            (request.record.clone(), request.action_key.clone())
        };
        let next = record.finish(if approved { ApprovalState::Approved } else { ApprovalState::Denied }, Some(ApprovalDecision {
            decision_id: uuid::Uuid::new_v4().to_string(), actor: lane.owner_key.clone(), approved, decided_at: Utc::now(),
        }));
        let slot = lane.action_decisions.slot(&action_key);
        let mut decision = slot.lock().await;
        // A dropped or indeterminate denial write keeps this exact action
        // closed until authoritative readback resolves the challenge.
        if !approved { decision.unconfirmed_denials.insert(record.challenge_id.clone()); }
        if !self.ledger.transition(&record, &next).await? {
            let current = self.ledger.list(&record.owner_key, run_id).await?.into_iter()
                .find(|current| current.storage_key() == record.storage_key());
            if let Some(current) = &current {
                if current.state == ApprovalState::Denied { decision.denied = true; }
                if current.state != ApprovalState::Pending { decision.unconfirmed_denials.remove(&record.challenge_id); }
            }
            drop(decision);
            if let Some(current) = current { lane.publish_record(&current).await; }
            return Ok(None);
        }
        if next.state == ApprovalState::Denied { decision.denied = true; }
        decision.unconfirmed_denials.remove(&record.challenge_id);
        drop(decision);
        let delivered = {
            let mut pending = lane.pending.lock().map_err(|_| anyhow::anyhow!("Approval request unavailable"))?;
            if pending.as_ref().is_some_and(|request| request.snapshot.approval_id == record.challenge_id) {
                pending.take().is_some_and(|request| !lane.cancellation.is_cancelled() && !request.caller_cancellation.is_cancelled() && request.record.expires_at > Utc::now() && request.reply.send(approved).is_ok())
            } else { false }
        };
        lane.publish_record(&next).await;
        Ok(Some((next, delivered)))
    }

    pub(crate) async fn records(
        &self, owner: &str, run: &str, workspace: Option<&str>,
    ) -> anyhow::Result<(bool, Vec<ApprovalRecordView>)> {
        let mut records = self.ledger.list(owner, run).await?;
        records.retain(|record| record.workspace_id.as_deref().is_none_or(|id| Some(id) == workspace));
        let lane = self.roots.lock().map_err(|_| anyhow::anyhow!("Approval index unavailable"))?
            .get(run).and_then(std::sync::Weak::upgrade);
        for record in &mut records {
            if record.state == ApprovalState::Pending && record.expires_at <= Utc::now() {
                let next = record.finish(ApprovalState::Expired, None);
                if self.ledger.transition(record, &next).await? {
                    *record = next;
                    if let Some(lane) = &lane { lane.publish_record(record).await; }
                } else if let Some(current) = self.ledger.list(owner, run).await?.into_iter()
                    .find(|current| current.storage_key() == record.storage_key()) { *record = current; }
            }
        }
        records.sort_by(|left, right| left.created_at.cmp(&right.created_at)
            .then_with(|| left.challenge_id.cmp(&right.challenge_id)));
        // A different issuer may still be active against shared storage. Reads
        // cannot infer its retirement or manufacture interruption evidence.
        let mut views = Vec::with_capacity(records.len());
        for mut record in records {
            let resolvable = record.state == ApprovalState::Pending
                && record.issuer_id == self.ledger.issuer_id
                && record.expires_at > Utc::now()
                && lane.as_ref().is_some_and(|lane| {
                    lane.owner_key == owner && !lane.cancellation.is_cancelled()
                        && lane.pending.lock().ok().is_some_and(|pending| {
                            pending.as_ref().is_some_and(|request| {
                                request.record == record && !request.caller_cancellation.is_cancelled() && !request.reply.is_closed()
                            })
                        })
                });
            let mut recovery_available = false;
            if record.state == ApprovalState::Pending && let Some(continuation) = &record.continuation
                && let Some(store) = &self.ledger.store
            {
                match store.load_checkpoint_resume(owner, run, &continuation.checkpoint_id).await {
                    Ok(Some(envelope)) if super::recovery::protected_call(&record, &envelope).is_ok() => recovery_available = true,
                    Ok(_) => {
                        let next = record.finish(ApprovalState::Invalidated, None);
                        if self.ledger.transition(&record, &next).await? {
                            record = next;
                            if let Some(lane) = &lane { lane.publish_record(&record).await; }
                        } else if let Some(current) = self.ledger.list(owner, run).await?.into_iter()
                            .find(|current| current.storage_key() == record.storage_key()) { record = current; }
                    }
                    Err(error) => {
                        if error.downcast_ref::<crate::uar::persistence::checkpoint_resume::CheckpointResumeError>()
                            .is_some_and(|error| matches!(error, crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Invalid)) {
                            let next = record.finish(ApprovalState::Invalidated, None);
                            if self.ledger.transition(&record, &next).await? {
                                record = next;
                                if let Some(lane) = &lane { lane.publish_record(&record).await; }
                            } else if let Some(current) = self.ledger.list(owner, run).await?.into_iter()
                                .find(|current| current.storage_key() == record.storage_key()) { record = current; }
                        } else { return Err(error); }
                    }
                }
            }
            views.push(ApprovalRecordView { resolvable: resolvable && record.state == ApprovalState::Pending,
                record, recovery_available });
        }
        Ok((self.ledger.store.as_ref().is_some_and(|store| store.supports_durable_approvals()), views))
    }
}

impl RootApprovalChannel {
    pub(crate) async fn finish_cancelled_root(&self, run_id: &str) -> anyhow::Result<()> {
        if self.lane.run_id != run_id || !self.lane.cancellation.is_cancelled() {
            return Ok(());
        }
        let _resolution = self.lane.resolution.lock().await;
        if let Some(host) = self.lane.recovery.get() {
            let cleanup = self.lane.cleanup.lock().map_err(|_| anyhow::anyhow!("Approval cleanup unavailable"))?
                .values().cloned().collect::<Vec<_>>();
            for pending in cleanup {
                let result = host.admission.cancel(&pending.invocation, &pending.admission_id,
                    crate::uar::runtime::tool_admission::AdmissionCancellationReason::Cancelled).await?;
                anyhow::ensure!(result != crate::uar::runtime::tool_admission::AdmissionCancellationOutcome::AlreadyClaimed,
                    "Approval effect may already be claimed");
            }
            self.lane.cleanup.lock().map_err(|_| anyhow::anyhow!("Approval cleanup unavailable"))?.clear();
        }
        self.lane.settle_cancelled_approvals(true).await
    }
}

impl RootLane {
    // The root resolution mutex must cover both the cause and the ledger transition.
    async fn settle_cancelled_approvals(&self, allow_preservation: bool) -> anyhow::Result<()> {
        let records = self.ledger.list(&self.owner_key, &self.run_id).await?;
        for record in records {
            if record.issuer_id != self.ledger.issuer_id || record.state != ApprovalState::Pending {
                continue;
            }
            let now = Utc::now();
            let next = if record.expires_at <= now {
                record.expire()
            } else if allow_preservation && self.preserve_on_shutdown(&record) {
                if record.shutdown_preserved_at.is_some() { continue; }
                record.preserve_on_shutdown(now)
            } else {
                record.finish(ApprovalState::Cancelled, None)
            };
            if self.ledger.transition(&record, &next).await? {
                self.publish_record(&next).await;
            } else {
                let current = self.ledger.list(&self.owner_key, &self.run_id).await?;
                anyhow::ensure!(current.iter().any(|row| row.storage_key() == record.storage_key()
                    && (row.state != ApprovalState::Pending || row == &next)),
                    "Approval cancellation or preservation remains unconfirmed");
            }
        }
        Ok(())
    }

    pub(super) fn preserve_on_shutdown(&self, record: &ApprovalRecord) -> bool {
        record.state == ApprovalState::Pending && record.expires_at > Utc::now()
            && record.continuation.is_some()
            && !self.explicitly_cancelled.load(std::sync::atomic::Ordering::Acquire)
            && self.ledger.store.as_ref().is_some_and(|store| store.supports_durable_approvals())
            && self.recovery.get().is_some_and(|host| host.shutdown.is_cancelled())
    }

    pub(super) async fn publish_record(&self, record: &ApprovalRecord) {
        if let Ok(value) = serde_json::to_value(record) {
            self.events.emit(NormalizedEvent::StatePatch {
                run_id: self.run_id.clone(),
                patch: vec![StatePatchOp { op: "add".to_owned(), path: "/approval".to_owned(), value: Some(value) }],
            }).await;
        }
    }

    pub(super) async fn finish_record(&self, record: &ApprovalRecord, state: ApprovalState) {
        let _resolution = self.resolution.lock().await;
        let next = record.finish(state, None);
        match self.ledger.transition(record, &next).await {
            Ok(true) => self.publish_record(&next).await,
            Ok(false) => {},
            Err(_) => tracing::error!("Approval terminal state could not be persisted"),
        }
    }
}

impl ApprovalLedger {
    pub(super) async fn create(&self, record: &ApprovalRecord) -> anyhow::Result<()> {
        if let Some(store) = &self.store { return store.create_approval_record(record).await; }
        let mut records = self.ephemeral.lock().map_err(|_| anyhow::anyhow!("Approval history unavailable"))?;
        anyhow::ensure!(!records.contains_key(&record.storage_key()), "Approval already exists");
        records.insert(record.storage_key(), record.clone());
        Ok(())
    }

    pub(super) async fn transition(&self, before: &ApprovalRecord, after: &ApprovalRecord) -> anyhow::Result<bool> {
        if let Some(store) = &self.store { return store.transition_approval_record(before, after).await; }
        before.validate_transition(after)?;
        let mut records = self.ephemeral.lock().map_err(|_| anyhow::anyhow!("Approval history unavailable"))?;
        if records.get(&before.storage_key()) != Some(before) { return Ok(false); }
        if matches!(after.state, ApprovalState::Approved | ApprovalState::Denied) && before.expires_at <= Utc::now() {
            records.insert(before.storage_key(), before.expire());
            return Ok(false);
        }
        records.insert(before.storage_key(), after.clone());
        Ok(true)
    }

    pub(super) async fn list(&self, owner: &str, run: &str) -> anyhow::Result<Vec<ApprovalRecord>> {
        if let Some(store) = &self.store { return store.list_approval_records(owner, run).await; }
        let records = self.ephemeral.lock().map_err(|_| anyhow::anyhow!("Approval history unavailable"))?;
        Ok(records.values().filter(|record| record.owner_key == owner && record.root_run_id == run).cloned().collect())
    }
}
