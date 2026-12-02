//! PostgreSQL's owner-qualified checkpoint store and trusted epoch fences.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use sqlx::{PgConnection, Row, postgres::PgRow};

use super::PostgresProvider;
use crate::uar::api::a2a::{durable::A2aBinding, types::TaskState};
use crate::uar::domain::runs::{Run, RunStatus};
use crate::uar::persistence::{
    accounting::{AccountingCall, AccountingState},
    agent_threads::{CanonicalToolReceipt, PersistedAgentThread, has_ambiguous_legacy_tool_outcomes},
    approval_decisions::{ApprovalRecord, ApprovalState},
    checkpoint_resume::{
        CheckpointClaimOutcome, CheckpointContinuationClaim, CheckpointExecutionKind, CheckpointResumeEnvelope,
        CheckpointResumeError,
    },
    run_history::{RunHistoryRecord, record_key},
    tool_admission::{ToolAdmissionEvidence, ToolAdmissionEvidenceState},
};
use crate::uar::runtime::{
    supervisor::{RecoveryTarget, SupervisorChallenge, SupervisorError, SupervisorRegistration,
        VerifiedSupervisorExclusion},
    thread::{AgentThreadStatus, approvals::recovery::{ApprovalCheckpoint, PENDING_APPROVAL_KEY, protected_call}},
};

pub(super) async fn lock_epoch(db: &mut PgConnection, epoch: &str, create: bool) -> Result<Option<String>> {
    if create {
        sqlx::query("INSERT INTO checkpoint_runtime_epochs (epoch, state) VALUES ($1, 'active')
            ON CONFLICT DO NOTHING")
            .bind(epoch).execute(&mut *db).await?;
    }
    Ok(sqlx::query_scalar("SELECT state FROM checkpoint_runtime_epochs WHERE epoch=$1 AND
        (state!='supervisor_excluded' OR EXISTS (SELECT 1 FROM supervisor_challenges
            WHERE epoch=$1 AND generation=2 AND observation IS NOT NULL)) FOR UPDATE")
        .bind(epoch).fetch_optional(db).await?)
}

pub(super) async fn require_active_epoch(db: &mut PgConnection, epoch: &str) -> Result<()> {
    if lock_epoch(db, epoch, true).await?.as_deref() != Some("active") {
        return Err(CheckpointResumeError::ExecutorClosed.into());
    }
    Ok(())
}

pub(super) async fn save(store: &PostgresProvider, envelope: &CheckpointResumeEnvelope) -> Result<()> {
    envelope.validate()?;
    let checkpoint = envelope.checkpoint()?;
    let created = chrono::DateTime::parse_from_rfc3339(&checkpoint.created_at)?.to_utc();
    let data = serde_json::to_string(envelope)?;
    let mut tx = store.pool.begin().await?;
    let epoch = lock_epoch(&mut tx, &envelope.source_runtime_epoch, true).await?;
    let active = epoch.as_deref() == Some("active");
    if active {
        sqlx::query("INSERT INTO checkpoint_resume_envelopes
            (owner_key, source_run_id, checkpoint_id, source_epoch, revision, created_at, data)
            VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING")
            .bind(&envelope.owner_key).bind(&envelope.source_run_id).bind(&envelope.checkpoint_id)
            .bind(&envelope.source_runtime_epoch).bind(&envelope.checkpoint_revision)
            .bind(created).bind(&data).execute(&mut *tx).await?;
    }
    // An acknowledged identical record survives an epoch closing between a
    // commit and a retry. Closing an epoch still prevents any new record.
    let saved: Option<String> = sqlx::query_scalar("SELECT data FROM checkpoint_resume_envelopes
        WHERE owner_key=$1 AND source_run_id=$2 AND checkpoint_id=$3 AND source_epoch=$4 AND revision=$5")
        .bind(&envelope.owner_key).bind(&envelope.source_run_id).bind(&envelope.checkpoint_id)
        .bind(&envelope.source_runtime_epoch).bind(&envelope.checkpoint_revision)
        .fetch_optional(&mut *tx).await?;
    if saved.as_deref() != Some(data.as_str()) {
        return Err(if active { CheckpointResumeError::Conflict } else { CheckpointResumeError::ExecutorClosed }.into());
    }
    tx.commit().await?;
    Ok(())
}

fn decode(row: PgRow, owner: &str, run: &str) -> Result<CheckpointResumeEnvelope> {
    let data: String = row.try_get("data")?;
    let envelope: CheckpointResumeEnvelope = serde_json::from_str(&data)?;
    envelope.validate()?;
    if envelope.owner_key != owner || envelope.source_run_id != run
        || envelope.checkpoint_id != row.try_get::<String, _>("checkpoint_id")?
        || envelope.source_runtime_epoch != row.try_get::<String, _>("source_epoch")?
        || envelope.checkpoint_revision != row.try_get::<String, _>("revision")?
    {
        return Err(CheckpointResumeError::Invalid.into());
    }
    Ok(envelope)
}

pub(super) async fn load(store: &PostgresProvider, owner: &str, run: &str, checkpoint: &str)
    -> Result<Option<CheckpointResumeEnvelope>>
{
    let row = sqlx::query("SELECT checkpoint_id, source_epoch, revision, data FROM checkpoint_resume_envelopes
        WHERE owner_key=$1 AND source_run_id=$2 AND checkpoint_id=$3")
        .bind(owner).bind(run).bind(checkpoint).fetch_optional(&store.pool).await?;
    row.map(|row| decode(row, owner, run)).transpose()
}

pub(super) async fn list(store: &PostgresProvider, owner: &str, run: &str)
    -> Result<Vec<CheckpointResumeEnvelope>>
{
    sqlx::query("SELECT checkpoint_id, source_epoch, revision, data FROM checkpoint_resume_envelopes
        WHERE owner_key=$1 AND source_run_id=$2 ORDER BY created_at, checkpoint_id")
        .bind(owner).bind(run).fetch_all(&store.pool).await?
        .into_iter().map(|row| decode(row, owner, run)).collect()
}

pub(super) async fn exclude_epoch(store: &PostgresProvider, epoch: &str) -> Result<()> {
    if epoch.is_empty() { return Err(CheckpointResumeError::Invalid.into()); }
    let result = sqlx::query("INSERT INTO checkpoint_runtime_epochs (epoch, state, excluded_at)
        VALUES ($1, 'orderly_excluded', clock_timestamp()) ON CONFLICT (epoch) DO UPDATE
        SET state='orderly_excluded', excluded_at=COALESCE(checkpoint_runtime_epochs.excluded_at, EXCLUDED.excluded_at)
        WHERE checkpoint_runtime_epochs.state IN ('active', 'orderly_excluded')")
        .bind(epoch).execute(&store.pool).await?;
    if result.rows_affected() != 1 { return Err(CheckpointResumeError::ExecutorClosed.into()); }
    Ok(())
}

pub(super) async fn register(store: &PostgresProvider, domain: &SupervisorRegistration) -> Result<()> {
    let data = serde_json::to_string(domain)?;
    let result = sqlx::query("INSERT INTO checkpoint_runtime_epochs (epoch, state, registration)
        VALUES ($1, 'active', $2) ON CONFLICT (epoch) DO UPDATE SET registration=EXCLUDED.registration
        WHERE checkpoint_runtime_epochs.state='active' AND (checkpoint_runtime_epochs.registration IS NULL
            OR checkpoint_runtime_epochs.registration=EXCLUDED.registration)")
        .bind(&domain.runtime_epoch).bind(data).execute(&store.pool).await?;
    if result.rows_affected() != 1 { return Err(SupervisorError::Conflict.into()); }
    Ok(())
}

pub(super) async fn load_domain(store: &PostgresProvider, epoch: &str) -> Result<Option<SupervisorRegistration>> {
    let data: Option<String> = sqlx::query_scalar("SELECT registration FROM checkpoint_runtime_epochs
        WHERE epoch=$1 AND registration IS NOT NULL")
        .bind(epoch).fetch_optional(&store.pool).await?;
    let record: Option<SupervisorRegistration> = data.map(|data| serde_json::from_str(&data)).transpose()?;
    if record.as_ref().is_some_and(|domain| domain.runtime_epoch != epoch) {
        return Err(SupervisorError::Invalid.into());
    }
    Ok(record)
}

pub(super) async fn create_challenge(store: &PostgresProvider, challenge: &SupervisorChallenge) -> Result<()> {
    if challenge.generation != 1 || uuid::Uuid::parse_str(&challenge.id).is_err() {
        return Err(SupervisorError::Invalid.into());
    }
    let result = sqlx::query("INSERT INTO supervisor_challenges (id, epoch, data)
        SELECT $1, epoch, $2 FROM checkpoint_runtime_epochs WHERE epoch=$3 AND registration=$4
        ON CONFLICT DO NOTHING")
        .bind(&challenge.id).bind(serde_json::to_string(challenge)?)
        .bind(&challenge.registration.runtime_epoch).bind(serde_json::to_string(&challenge.registration)?)
        .execute(&store.pool).await?;
    if result.rows_affected() != 1 { return Err(SupervisorError::Conflict.into()); }
    Ok(())
}

pub(super) async fn load_challenge(store: &PostgresProvider, id: &str) -> Result<Option<SupervisorChallenge>> {
    let data: Option<String> = sqlx::query_scalar("SELECT data FROM supervisor_challenges WHERE id=$1 AND generation=1")
        .bind(id).fetch_optional(&store.pool).await?;
    let challenge: Option<SupervisorChallenge> = data.map(|data| serde_json::from_str(&data)).transpose()?;
    if challenge.as_ref().is_some_and(|challenge| challenge.id != id || challenge.generation != 1) {
        return Err(SupervisorError::Invalid.into());
    }
    Ok(challenge)
}

pub(super) async fn supervisor_exclusion(store: &PostgresProvider, proof: &VerifiedSupervisorExclusion) -> Result<()> {
    let challenge = proof.challenge();
    let epoch = &challenge.registration.runtime_epoch;
    match &challenge.target {
        RecoveryTarget::CheckpointEpoch { runtime_epoch } if runtime_epoch == epoch => {}
        RecoveryTarget::TeamOwner { fence } if fence.incarnation_id == challenge.registration.team_incarnation => {}
        _ => return Err(SupervisorError::Invalid.into()),
    }
    let mut tx = store.pool.begin().await?;
    let closed = sqlx::query("UPDATE checkpoint_runtime_epochs SET state='supervisor_excluded', excluded_at=clock_timestamp()
        WHERE epoch=$1 AND registration=$2 AND state IN ('active','supervisor_excluded')")
        .bind(epoch).bind(serde_json::to_string(&challenge.registration)?).execute(&mut *tx).await?;
    if closed.rows_affected() != 1 { return Err(SupervisorError::Conflict.into()); }
    let consumed = sqlx::query("UPDATE supervisor_challenges SET generation=2, observation=$4, consumed_at=clock_timestamp()
        WHERE id=$1 AND epoch=$2 AND data=$3 AND generation=1")
        .bind(&challenge.id).bind(epoch).bind(serde_json::to_string(challenge)?)
        .bind(proof.observation_json()).execute(&mut *tx).await?;
    if consumed.rows_affected() != 1 { return Err(SupervisorError::Conflict.into()); }
    tx.commit().await?;
    Ok(())
}

/// The claim cannot turn the checkpoint's old approval marker into permission.
/// A current owner decision still has to win the existing approval CAS.
async fn pending_approval(db: &mut PgConnection, envelope: &CheckpointResumeEnvelope)
    -> Result<Option<ApprovalRecord>>
{
    let state = envelope.checkpoint()?.try_restore_state()?;
    let Some(value) = state.data.get(PENDING_APPROVAL_KEY) else { return Ok(None); };
    let marker: ApprovalCheckpoint = serde_json::from_value(value.clone())?;
    let rows = sqlx::query("SELECT data FROM approval_records WHERE owner_key=$1 AND root_run_id=$2
        AND challenge_id=$3 AND state='pending' FOR SHARE")
        .bind(&envelope.owner_key).bind(&envelope.source_run_id).bind(&marker.challenge_id)
        .fetch_all(&mut *db).await?;
    let [row] = rows.as_slice() else { return Err(CheckpointResumeError::AdmissionDenied.into()); };
    let record: ApprovalRecord = serde_json::from_value(row.try_get("data")?)?;
    protected_call(&record, envelope)?;
    if record.state != ApprovalState::Pending || record.decision.is_some() || record.expires_at <= chrono::Utc::now() {
        return Err(CheckpointResumeError::AdmissionDenied.into());
    }
    Ok(Some(record))
}

async fn require_resolved_effects(db: &mut PgConnection, envelope: &CheckpointResumeEnvelope,
    source: &Run, orderly: bool, approval: Option<&ApprovalRecord>) -> Result<()>
{
    let epoch = envelope.source_runtime_epoch.as_str();
    let run = envelope.source_run_id.as_str();
    let subject = source.user_id.as_deref().ok_or(CheckpointResumeError::Invalid)?;
    let owner = envelope.owner_key.as_str();
    let team_owner = source.context.pointer("/effective_collaboration_binding/ownerId").and_then(serde_json::Value::as_str);
    let uncertain = CheckpointResumeError::PredecessorUncertain;
    let mut native_cancelled = false;
    if let Some(row) = sqlx::query("SELECT data FROM durable_run_records WHERE key=$1 AND run_id=$2 FOR SHARE")
        .bind(record_key(run)).bind(run).fetch_optional(&mut *db).await?
    {
        let history: RunHistoryRecord = serde_json::from_value(row.try_get("data")?)?;
        let native: Run = serde_json::from_value(history.run)?;
        if history.run_id != run || native.run_id != run || native.agent_id != source.agent_id
            || native.user_id.as_deref() != Some(subject) || native.conversation_id != source.conversation_id
        {
            return Err(uncertain.into());
        }
        native_cancelled = native.status == RunStatus::Cancelled;
    }
    let mut runs = BTreeSet::from([run.to_owned()]);
    for row in sqlx::query("SELECT data FROM agent_threads WHERE root_run_id=$1 ORDER BY owner_id, thread_id FOR SHARE")
        .bind(run).fetch_all(&mut *db).await?
    {
        let thread: PersistedAgentThread = serde_json::from_value(row.try_get("data")?)?;
        thread.validate(subject)?;
        if thread.thread.root_run_id != run { return Err(uncertain.into()); }
        if thread.thread.parent_thread_id.is_none() && thread.thread.status == AgentThreadStatus::Cancelled {
            if thread.thread.run_id.as_deref() != Some(run) || thread.thread.artifact_id != source.agent_id {
                return Err(uncertain.into());
            }
            native_cancelled = true;
        }
        if thread.thread.remote.is_some() && !matches!(thread.thread.status, AgentThreadStatus::Completed | AgentThreadStatus::Cancelled) {
            return Err(uncertain.into());
        }
        if let Some(id) = thread.thread.run_id { runs.insert(id); }
    }
    let scope = EffectScope { epoch, run, subject, owner, team_owner };
    let preserved = scope.require_settled(db, &runs.into_iter().collect::<Vec<_>>(),
        approval, orderly, false).await?;
    if native_cancelled && !preserved { return Err(uncertain.into()); }
    Ok(())
}

pub(super) struct EffectScope<'a> {
    pub(super) epoch: &'a str,
    pub(super) run: &'a str,
    pub(super) subject: &'a str,
    pub(super) owner: &'a str,
    pub(super) team_owner: Option<&'a str>,
}

impl EffectScope<'_> {
    pub(super) async fn require_settled(&self, db: &mut PgConnection, runs: &[String],
        approval: Option<&ApprovalRecord>, orderly: bool, cancelling: bool) -> Result<bool>
    {
        let Self { epoch, run, subject, owner, team_owner } = *self;
        let uncertain = CheckpointResumeError::PredecessorUncertain;
        // A different owner on this exact run is ambiguous. Do not filter it away
        // as though the execution had no tools or outstanding liabilities.
        let mut invocations = BTreeMap::new();
        let mut approval_evidence = Vec::new();
        for row in sqlx::query("SELECT owner_id, root_run_id, run_id, data FROM tool_admission_evidence
            WHERE root_run_id=$1 OR run_id=ANY($2)")
            .bind(run).bind(runs).fetch_all(&mut *db).await?
        {
            let evidence: ToolAdmissionEvidence = serde_json::from_value(row.try_get("data")?)?;
            evidence.validate()?;
            if evidence.root_run_id != row.try_get::<String, _>("root_run_id")?
                || evidence.run_id != row.try_get::<String, _>("run_id")?
                || evidence.owner_id != row.try_get::<String, _>("owner_id")?
            {
                return Err(uncertain.into());
            }
            if approval.is_some_and(|record| record.admission_id.as_deref() == Some(evidence.admission_id.as_str())) {
                approval_evidence.push(evidence);
                continue;
            }
            if evidence.runtime_epoch != epoch {
                if cancelling { return Err(uncertain.into()); }
                continue;
            }
            if (evidence.owner_id != subject && Some(evidence.owner_id.as_str()) != team_owner)
                || evidence.state == ToolAdmissionEvidenceState::OutcomeUnknown
                || has_ambiguous_legacy_tool_outcomes(&[], std::slice::from_ref(&evidence))
            {
                return Err(uncertain.into());
            }
            let key = (evidence.run_id, evidence.invocation_id, evidence.admission_id);
            let state = invocations.entry(key).or_insert((false, false));
            match evidence.state {
                ToolAdmissionEvidenceState::ClaimIntent => state.0 = true,
                ToolAdmissionEvidenceState::AwaitingApproval => {}
                _ => state.1 = true,
            }
        }
        let preserved = match approval {
            Some(record) => crate::uar::persistence::pending_approval_cancelled_on_shutdown(
                record, subject, epoch, orderly, approval_evidence.iter())?,
            None => false,
        };
        if invocations.values().any(|(intent, terminal)| *intent && !terminal) {
            return Err(uncertain.into());
        }
        for row in sqlx::query("SELECT owner_key, run_id, data FROM accounting_calls WHERE run_id=ANY($1)")
            .bind(runs).fetch_all(&mut *db).await?
        {
            let call: AccountingCall = serde_json::from_value(row.try_get("data")?)?;
            call.admission.validate()?;
            if row.try_get::<String, _>("owner_key")? != owner || call.admission.identity.owner != owner
                || call.admission.identity.run_id != row.try_get::<String, _>("run_id")?
                || call.state == AccountingState::Pending
            {
                return Err(uncertain.into());
            }
        }
        for row in sqlx::query("SELECT owner_id, run_id, call_id, data FROM canonical_tool_receipts WHERE run_id=ANY($1)")
            .bind(runs).fetch_all(&mut *db).await?
        {
            let receipt: CanonicalToolReceipt = serde_json::from_value(row.try_get("data")?)?;
            receipt.validate()?;
            if row.try_get::<String, _>("owner_id")? != subject || receipt.owner_id != subject
                || receipt.principal_key.as_deref() != Some(owner)
                || receipt.run_id != row.try_get::<String, _>("run_id")?
                || receipt.call_id != row.try_get::<String, _>("call_id")?
                || receipt.outcome.is_none_or(|outcome| outcome == crate::mcp::outcome::ToolOutcome::OutcomeUnknown)
                || approval.is_some_and(|record| record.tool_call_id == receipt.call_id)
            {
                return Err(uncertain.into());
            }
        }
        Ok(preserved)
    }
}

// A2A reserves the continuation run before invoking the checkpoint host. Lock
// that exact task row too, so a cancellation already committed there is final
// even before the protocol's separate cleanup transaction marks the envelope.
async fn require_uncancelled_binding(db: &mut PgConnection, envelope: &CheckpointResumeEnvelope,
    source: &Run, claim: &CheckpointContinuationClaim) -> Result<()>
{
    let agent = source.agent_id.as_str();
    let session = source.conversation_id.as_deref().ok_or(CheckpointResumeError::Invalid)?;
    // The reservation may have advanced beyond both run IDs before this
    // transaction starts. Resolve the same session identity as the actor host.
    let context = if let Some(digest) = session.strip_prefix("a2a-context-") {
        let contexts: Vec<String> = sqlx::query_scalar("SELECT context_id FROM a2a_contexts WHERE owner_key=$1 AND agent_id=$2")
            .bind(&envelope.owner_key).bind(agent).fetch_all(&mut *db).await?;
        contexts.into_iter().find(|id| A2aBinding::storage_key_for(&envelope.owner_key, agent, id) == digest)
    } else { None };
    let slot: Option<String> = if let Some(id) = &context {
        let task: String = sqlx::query_scalar("SELECT task_id FROM a2a_contexts
            WHERE owner_key=$1 AND agent_id=$2 AND context_id=$3 FOR SHARE")
            .bind(&envelope.owner_key).bind(agent).bind(id).fetch_optional(&mut *db).await?
            .ok_or(CheckpointResumeError::Conflict)?;
        Some(task)
    } else { None };
    let runs = [claim.source_run_id.as_str(), claim.continuation_run_id.as_str()];
    let rows = sqlx::query("SELECT task_id, data FROM a2a_bindings WHERE owner_key=$1 AND agent_id=$2 AND
        (data->>'run_id'=ANY($3) OR data->'initial_admission'->>'run_id'=$4
        OR data->'prior_turns' @> jsonb_build_array(jsonb_build_object('run_id',$4::text)) OR task_id=$5)
        ORDER BY task_id FOR SHARE")
        .bind(&envelope.owner_key).bind(agent).bind(runs.as_slice()).bind(&claim.source_run_id).bind(&slot)
        .fetch_all(&mut *db).await?;
    if rows.len() > 1 || (rows.is_empty() && (slot.is_some() || envelope.execution_definition()?.kind == CheckpointExecutionKind::A2aToolLoop)) {
        return Err(CheckpointResumeError::Conflict.into());
    }
    for row in rows {
        let binding: A2aBinding = serde_json::from_value(row.try_get("data")?)?;
        binding.validate()?;
        if binding.owner_key != envelope.owner_key || binding.agent_id != agent
            || binding.task_id != row.try_get::<String, _>("task_id")? || !runs.contains(&binding.run_id.as_str())
            || slot.as_ref().is_some_and(|task| task != &binding.task_id)
            || context.as_ref().is_some_and(|id| id != &binding.context_id)
            || binding.cancellation_requested || binding.task.status.state == TaskState::Canceled
        {
            return Err(CheckpointResumeError::Conflict.into());
        }
    }
    Ok(())
}

pub(super) async fn lock_source_slot(db: &mut PgConnection, owner: &str, run: &str) -> Result<()> {
    let slot = crate::uar::persistence::tenant_storage_key(owner, run);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('uar_checkpoint_claim:' || $1, 0))")
        .bind(slot).execute(db).await?;
    Ok(())
}

pub(super) async fn claim(store: &PostgresProvider, envelope: &CheckpointResumeEnvelope,
    claim: &CheckpointContinuationClaim) -> Result<CheckpointClaimOutcome>
{
    claim.validate(envelope)?;
    envelope.require_claimable_execution()?;
    let mut tx = store.pool.begin().await?;
    // The slot lock exists before its first insert, including when callers
    // choose different checkpoint revisions of the same source run.
    lock_source_slot(&mut tx, &claim.owner_key, &claim.source_run_id).await?;
    let cancelled: bool = sqlx::query_scalar("SELECT cancelled FROM checkpoint_resume_envelopes
        WHERE owner_key=$1 AND source_run_id=$2 AND checkpoint_id=$3 AND source_epoch=$4
          AND revision=$5 AND data=$6 FOR SHARE")
        .bind(&claim.owner_key).bind(&claim.source_run_id).bind(&claim.checkpoint_id)
        .bind(&claim.source_runtime_epoch).bind(&claim.checkpoint_revision)
        .bind(serde_json::to_string(envelope)?).fetch_optional(&mut *tx).await?
        .ok_or(CheckpointResumeError::Conflict)?;
    let old = sqlx::query("SELECT checkpoint_id, executor_epoch, data FROM checkpoint_resume_claims
        WHERE owner_key=$1 AND source_run_id=$2 FOR UPDATE")
        .bind(&claim.owner_key).bind(&claim.source_run_id).fetch_optional(&mut *tx).await?;
    if let Some(row) = old {
        if row.try_get::<String, _>("checkpoint_id")? != envelope.checkpoint_id {
            return Err(CheckpointResumeError::Conflict.into());
        }
        let data: String = row.try_get("data")?;
        let previous: CheckpointContinuationClaim = serde_json::from_str(&data)?;
        previous.validate(envelope)?;
        if previous.executor_runtime_epoch != row.try_get::<String, _>("executor_epoch")? {
            return Err(CheckpointResumeError::Invalid.into());
        }
        // A retained claim cannot prove its continuation never issued effects.
        return Ok(CheckpointClaimOutcome::Existing(previous));
    }
    if cancelled { return Err(CheckpointResumeError::Conflict.into()); }

    let source = claim.source_runtime_epoch.as_str();
    let executor = claim.executor_runtime_epoch.as_str();
    let mut epochs = [source, executor];
    epochs.sort_unstable();
    let mut orderly = false;
    for epoch in epochs {
        if epoch == executor {
            require_active_epoch(&mut tx, executor).await?;
        } else {
            orderly = match lock_epoch(&mut tx, source, false).await?.as_deref() {
                Some("orderly_excluded") => true,
                Some("supervisor_excluded") => false,
                _ => return Err(CheckpointResumeError::PredecessorUncertain.into()),
            };
        }
    }

    let native_source = envelope.source_run()?;
    if native_source.status == RunStatus::Cancelled { return Err(CheckpointResumeError::Conflict.into()); }
    require_uncancelled_binding(&mut tx, envelope, &native_source, claim).await?;
    let approval = pending_approval(&mut tx, envelope).await?;
    require_resolved_effects(&mut tx, envelope, &native_source, orderly, approval.as_ref()).await?;
    let data = serde_json::to_string(claim)?;
    let saved: Option<String> = sqlx::query_scalar("INSERT INTO checkpoint_resume_claims
        (owner_key,source_run_id,checkpoint_id,executor_epoch,data) VALUES ($1,$2,$3,$4,$5)
        ON CONFLICT DO NOTHING RETURNING data")
        .bind(&claim.owner_key).bind(&claim.source_run_id).bind(&claim.checkpoint_id)
        .bind(executor).bind(&data).fetch_optional(&mut *tx).await?;
    let saved = saved.ok_or(CheckpointResumeError::Conflict)?;
    let durable: CheckpointContinuationClaim = serde_json::from_str(&saved)?;
    if &durable != claim { return Err(CheckpointResumeError::Conflict.into()); }
    tx.commit().await?;
    Ok(CheckpointClaimOutcome::Acquired(durable))
}
