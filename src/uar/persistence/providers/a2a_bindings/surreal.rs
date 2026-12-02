use super::SurrealDbProvider;
use surrealdb::types::{QueryError, SurrealValue};
use crate::uar::api::a2a::durable::A2aBinding;

pub(super) async fn create(store: &SurrealDbProvider, record: &A2aBinding) -> anyhow::Result<bool> {
    anyhow::ensure!(store.durable_instances, "Durable A2A correlation unavailable");
    record.validate()?;
    anyhow::ensure!(record.revision == 1, "Initial A2A revision must be one");
    let mut response = store.db.query("BEGIN TRANSACTION; LET $old = (SELECT * FROM type::record('a2a_bindings', $key))[0]; IF $old != NONE { THROW 'uar_a2a_binding_exists'; }; LET $slot = (SELECT * FROM type::record('a2a_contexts', $context))[0]; IF $slot != NONE { LET $prior = (SELECT * FROM type::record('a2a_bindings', $slot.binding_key))[0]; IF $prior == NONE OR $prior.context_closed != true { THROW 'uar_a2a_context_active'; }; }; CREATE type::record('a2a_bindings', $key) CONTENT $payload; UPSERT type::record('a2a_contexts', $context) SET binding_key = $key, admitted_run_id = $run; COMMIT TRANSACTION;")
        .bind(("key", record.storage_key())).bind(("run", record.run_id.clone()))
        .bind(("context", A2aBinding::storage_key_for(&record.owner_key, &record.agent_id, &record.context_id)))
        .bind(("payload", serde_json::json!({"owner_key": record.owner_key, "agent_id": record.agent_id,
            "context_closed": record.context_closed(), "data": serde_json::to_string(record)?}))).await?;
    let errors = response.take_errors();
    if errors.values().any(|error| error.to_string().contains("uar_a2a_binding_exists")
        || error.to_string().contains("uar_a2a_context_active")) { return Ok(false); }
    let mut errors = errors;
    if let Some(index) = errors.iter().find_map(|(index, error)|
        matches!(error.query_details(), Some(QueryError::TransactionConflict)).then_some(*index)) {
        let task = load(store, &record.owner_key, &record.agent_id, &record.task_id).await;
        let slot = load_context(store, &record.owner_key, &record.agent_id, &record.context_id).await;
        if matches!(task, Ok(Some(_))) || matches!(slot, Ok(Some(current)) if !current.context_closed()) {
            return Ok(false);
        }
        if let Some(error) = errors.remove(&index) { return Err(error.into()); }
    }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) { return Err(error.into()); }
    Ok(true)
}

async fn load_raw(store: &SurrealDbProvider, owner: &str, agent: &str, task: &str) -> anyhow::Result<Option<(String, A2aBinding)>> {
    anyhow::ensure!(store.durable_instances, "Durable A2A correlation unavailable");
    let mut response = store.db.query("SELECT VALUE data FROM type::record('a2a_bindings', $key) WHERE owner_key = $owner AND agent_id = $agent")
        .bind(("key", A2aBinding::storage_key_for(owner, agent, task)))
        .bind(("owner", owner.to_owned())).bind(("agent", agent.to_owned())).await?.check()?;
    let rows: Vec<String> = response.take(0)?;
    rows.into_iter().next().map(|row| {
        let record: A2aBinding = serde_json::from_str(&row)?;
        record.validate()?;
        anyhow::ensure!(record.owner_key == owner && record.agent_id == agent && record.task_id == task, "A2A persisted scope mismatch");
        Ok((row, record))
    }).transpose()
}

pub(super) async fn load(store: &SurrealDbProvider, owner: &str, agent: &str, task: &str) -> anyhow::Result<Option<A2aBinding>> {
    Ok(load_raw(store, owner, agent, task).await?.map(|(_, record)| record))
}

pub(super) async fn load_context(store: &SurrealDbProvider, owner: &str, agent: &str, context: &str) -> anyhow::Result<Option<A2aBinding>> {
    anyhow::ensure!(store.durable_instances, "Durable A2A correlation unavailable");
    let mut response = store.db.query("IF (SELECT * FROM type::record('a2a_contexts', $context))[0] != NONE {
            LET $slot = (SELECT * FROM type::record('a2a_contexts', $context))[0];
            LET $row = (SELECT * FROM type::record('a2a_bindings', $slot.binding_key))[0];
            IF $row = NONE { THROW 'a2a_context_binding_missing'; };
            RETURN { binding_key: $slot.binding_key, data: $row.data };
        };")
        .bind(("context", A2aBinding::storage_key_for(owner, agent, context))).await?.check()?;
    #[derive(serde::Deserialize, SurrealValue)]
    #[surreal(crate = "surrealdb::types")]
    struct Slot { binding_key: String, data: String }
    let slot: Option<Slot> = response.take(0)?;
    slot.map(|slot| {
        let record: A2aBinding = serde_json::from_str(&slot.data)?;
        record.validate()?;
        anyhow::ensure!(record.owner_key == owner && record.agent_id == agent && record.context_id == context
            && record.storage_key() == slot.binding_key, "A2A context binding mismatch");
        Ok(record)
    }).transpose()
}

pub(super) async fn transition(store: &SurrealDbProvider, before: &A2aBinding, after: &A2aBinding) -> anyhow::Result<bool> {
    anyhow::ensure!(store.durable_instances, "Durable A2A correlation unavailable");
    before.validate_transition(after)?;
    let Some((raw, current)) = load_raw(store, &before.owner_key, &before.agent_id, &before.task_id).await? else {
        return Ok(false);
    };
    if serde_json::to_value(&current)? != serde_json::to_value(before)? {
        return Ok(false);
    }
    if before.run_id != after.run_id && before.context_closed() {
        let mut response = store.db.query("BEGIN TRANSACTION;
            LET $slot = (SELECT * FROM type::record('a2a_contexts', $context))[0];
            LET $old = (SELECT * FROM type::record('a2a_bindings', $key))[0];
            IF $slot = NONE OR $slot.binding_key != $key OR $old = NONE OR $old.data != $before {
                THROW 'uar_a2a_reopen_conflict';
            };
            UPDATE type::record('a2a_contexts', $context) SET binding_key = $key, admitted_run_id = $run;
            UPDATE type::record('a2a_bindings', $key) SET data = $after, context_closed = false;
            COMMIT TRANSACTION;")
            .bind(("context", A2aBinding::storage_key_for(&before.owner_key, &before.agent_id, &before.context_id)))
            .bind(("key", before.storage_key())).bind(("before", raw.clone())).bind(("run", after.run_id.clone()))
            .bind(("after", serde_json::to_string(after)?)).await?;
        let errors = response.take_errors();
        if errors.values().any(|error| error.to_string().contains("uar_a2a_reopen_conflict")) { return Ok(false); }
        let mut errors = errors;
        if let Some(index) = errors.iter().find_map(|(index, error)|
            matches!(error.query_details(), Some(QueryError::TransactionConflict)).then_some(*index)) {
            let slot = load_context(store, &before.owner_key, &before.agent_id, &before.context_id).await;
            let row = load_raw(store, &before.owner_key, &before.agent_id, &before.task_id).await;
            if slot.is_ok_and(|slot| slot.is_none_or(|current| current.task_id != before.task_id))
                || row.is_ok_and(|row| row.is_none_or(|(data, _)| data != raw)) { return Ok(false); }
            if let Some(error) = errors.remove(&index) { return Err(error.into()); }
        }
        if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) { return Err(error.into()); }
        return Ok(true);
    }
    let mut response = store.db.query("UPDATE type::record('a2a_bindings', $key) SET data = $after, context_closed = $closed WHERE data = $before RETURN VALUE data")
        .bind(("key", before.storage_key())).bind(("before", raw.clone()))
        .bind(("after", serde_json::to_string(after)?)).bind(("closed", after.context_closed())).await?;
    let errors = response.take_errors();
    if errors.values().any(|error| matches!(error.query_details(), Some(QueryError::TransactionConflict)))
        && load_raw(store, &before.owner_key, &before.agent_id, &before.task_id).await
            .is_ok_and(|row| row.is_none_or(|(data, _)| data != raw)) {
        return Ok(false);
    }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) { return Err(error.into()); }
    let rows: Vec<String> = response.take(0)?;
    Ok(rows.len() == 1)
}

pub(super) async fn list(store: &SurrealDbProvider, owner: &str, agent: &str) -> anyhow::Result<Vec<A2aBinding>> {
    anyhow::ensure!(store.durable_instances, "Durable A2A correlation unavailable");
    let mut response = store.db.query("SELECT VALUE data FROM a2a_bindings WHERE owner_key = $owner AND agent_id = $agent")
        .bind(("owner", owner.to_owned())).bind(("agent", agent.to_owned())).await?.check()?;
    let rows: Vec<String> = response.take(0)?;
    rows.into_iter().map(|row| {
        let record: A2aBinding = serde_json::from_str(&row)?;
        record.validate()?;
        anyhow::ensure!(record.owner_key == owner && record.agent_id == agent, "A2A persisted scope mismatch");
        Ok(record)
    }).collect()
}

/// Old admission rows only have the nested, serialized run identity. Compare
/// the same scoped evidence bytes when committing the closure.
const CANCELLATION_SNAPSHOT: &str = "{
    evidence: (SELECT VALUE data FROM (SELECT data, encoding::json::decode(data) AS fact FROM tool_admission_evidence)
        WHERE fact.root_run_id=$run OR fact.run_id IN $runs ORDER BY data),
    calls: (SELECT VALUE data FROM accounting_calls WHERE run_id IN $runs ORDER BY data),
    receipts: (SELECT VALUE data FROM canonical_tool_receipts WHERE run_id IN $runs ORDER BY data),
    histories: (SELECT VALUE data FROM durable_run_records WHERE owner_key=$history_owner AND run_id IN $runs ORDER BY data),
    terminals: TERMINAL_ROWS,
    caller_tools: (SELECT VALUE data FROM client_tool_continuations WHERE source_run_id IN $runs LIMIT 1)
}";

#[derive(serde::Serialize, serde::Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
struct CancellationSnapshot {
    evidence: Vec<String>,
    calls: Vec<String>,
    receipts: Vec<String>,
    histories: Vec<String>,
    terminals: Vec<super::run_history::ArchivedTerminal>,
    caller_tools: Vec<String>,
}

impl CancellationSnapshot {
    fn settled(&self, owner: &str, user: &str, run: &str, runs: &[String], epoch: &str) -> anyhow::Result<bool> {
        use crate::uar::persistence::{
            accounting::{AccountingCall, AccountingState},
            agent_threads::{CanonicalToolReceipt, has_ambiguous_legacy_tool_outcomes},
            tool_admission::{ToolAdmissionEvidence, ToolAdmissionEvidenceState},
        };
        if !self.caller_tools.is_empty() { return Ok(false); }
        let mut invocations = std::collections::BTreeMap::new();
        for raw in &self.evidence {
            let fact: ToolAdmissionEvidence = serde_json::from_str(raw)?;
            fact.validate()?;
            if fact.owner_id != user || fact.runtime_epoch != epoch
                || (fact.root_run_id != run && !runs.contains(&fact.run_id))
                || fact.state == ToolAdmissionEvidenceState::OutcomeUnknown
                || has_ambiguous_legacy_tool_outcomes(&[], std::slice::from_ref(&fact))
            {
                return Ok(false);
            }
            let key = (fact.run_id, fact.invocation_id, fact.admission_id);
            let (claimed, terminal) = invocations.entry(key).or_insert((false, false));
            *claimed |= fact.state == ToolAdmissionEvidenceState::ClaimIntent;
            *terminal |= fact.state.is_terminal();
        }
        if invocations.values().any(|(claimed, terminal)| *claimed && !terminal) { return Ok(false); }
        for raw in &self.calls {
            let call: AccountingCall = serde_json::from_str(raw)?;
            call.admission.validate()?;
            if call.admission.identity.owner != owner || !runs.contains(&call.admission.identity.run_id)
                || call.state == AccountingState::Pending
            {
                return Ok(false);
            }
        }
        for raw in &self.receipts {
            let receipt: CanonicalToolReceipt = serde_json::from_str(raw)?;
            receipt.validate()?;
            if receipt.owner_id != user || receipt.principal_key.as_deref() != Some(owner)
                || !runs.contains(&receipt.run_id)
                || receipt.outcome.is_none_or(|outcome| outcome == crate::mcp::outcome::ToolOutcome::OutcomeUnknown)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

pub(super) async fn reconcile_cancellation(store: &SurrealDbProvider, owner: &str, user: &str,
    history_owner: &str, agent: &str, task: &str) -> anyhow::Result<Option<A2aBinding>>
{
    use crate::uar::persistence::{agent_threads::PersistedAgentThread, providers::a2a_cancellation,
        run_history::{RunHistoryRecord, record_key}, tenant_storage_key};
    let Some((before_raw, before)) = load_raw(store, owner, agent, task).await? else { return Ok(None); };
    let Some(after) = a2a_cancellation::closure(&before)? else { return Ok(None); };
    let Some(epoch) = before.runtime_epoch.as_deref() else { return Ok(None); };
    let mut response = store.db.query("SELECT VALUE state FROM type::record('checkpoint_runtime_epochs',$epoch)")
        .bind(("epoch", epoch.to_owned())).await?.check()?;
    let states: Vec<String> = response.take(0)?;
    if !matches!(states.as_slice(), [state] if matches!(state.as_str(), "orderly_excluded" | "supervisor_excluded")) {
        return Ok(None);
    }
    let mut response = store.db.query("SELECT VALUE data FROM agent_threads WHERE root_run_id=$run ORDER BY data")
        .bind(("run", before.run_id.clone())).await?.check()?;
    let raw_threads: Vec<String> = response.take(0)?;
    let threads = raw_threads.iter().map(|raw| serde_json::from_str(raw))
        .collect::<Result<Vec<PersistedAgentThread>, _>>()?;
    let mut runs = std::collections::BTreeSet::from([before.run_id.clone()]);
    runs.extend(threads.iter().filter_map(|row| row.thread.run_id.clone()));
    let runs: Vec<_> = runs.into_iter().collect();
    let snapshot_query = CANCELLATION_SNAPSHOT.replace("TERMINAL_ROWS", super::run_history::TERMINAL_ROWS);
    let mut response = store.db.query(format!("RETURN {snapshot_query};"))
        .bind(("run", before.run_id.clone())).bind(("runs", runs.clone()))
        .bind(("history_owner", history_owner.to_owned())).await?.check()?;
    let Some(snapshot): Option<CancellationSnapshot> = response.take(0)? else { return Ok(None); };
    if !snapshot.settled(owner, user, &before.run_id, &runs, epoch)? { return Ok(None); }
    let mut histories = std::collections::BTreeMap::new();
    let mut history_bytes = std::collections::BTreeMap::new();
    for raw in &snapshot.histories {
        let record: RunHistoryRecord = serde_json::from_str(raw)?;
        history_bytes.insert(record.run_id.clone(), raw);
        if !runs.contains(&record.run_id) || histories.insert(record.run_id.clone(), record).is_some() {
            return Ok(None);
        }
    }
    let events = snapshot.terminals.iter().map(super::run_history::ArchivedTerminal::event)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let Some(updates) = a2a_cancellation::changes(&before, user, history_owner, &threads, &histories, &events)?
        else { return Ok(None); };
    let mut history_changes = Vec::new();
    for next in updates.histories {
        let before_data = history_bytes.get(&next.run_id).ok_or_else(|| anyhow::anyhow!("Missing native history"))?;
        history_changes.push(serde_json::json!({
            "key": record_key(&next.run_id), "run": next.run_id, "revision": i64::try_from(next.revision)?,
            "before": before_data, "after": serde_json::to_string(&next)?,
        }));
    }
    let mut changes = Vec::new();
    for (thread, raw) in threads.iter().zip(&raw_threads) {
        let next = updates.threads.iter().find(|next| next.thread.thread_id == thread.thread.thread_id);
        changes.push(serde_json::json!({
            "key": tenant_storage_key(user, &thread.thread.thread_id), "before": raw,
            "update": next.is_some(), "payload": next.map(super::agent_thread_payload).transpose()?,
        }));
    }
    let query = r"BEGIN TRANSACTION;
        LET $epoch = (SELECT * FROM type::record('checkpoint_runtime_epochs',$epoch_id))[0];
        IF $epoch = NONE OR $epoch.state NOT IN ['orderly_excluded','supervisor_excluded'] { THROW 'a2a_cancellation_unconfirmed'; };
        IF $epoch.state = 'supervisor_excluded' {
            IF $epoch.exclusion_id = NONE { THROW 'a2a_cancellation_unconfirmed'; };
            LET $proof = (SELECT * FROM type::record('supervisor_exclusions',$epoch.exclusion_id))[0];
            LET $challenge = (SELECT * FROM type::record('supervisor_challenges',$epoch.exclusion_id))[0];
            IF $proof = NONE OR $proof.observation_data = NONE OR $challenge = NONE OR $challenge.generation != 2
                OR $challenge.state != 'consumed' OR $challenge.data != $proof.challenge_data { THROW 'a2a_cancellation_unconfirmed'; };
        };
        LET $slot = (SELECT * FROM type::record('a2a_contexts',$context))[0];
        LET $binding = (SELECT * FROM type::record('a2a_bindings',$key))[0];
        IF $slot = NONE OR $slot.binding_key != $key OR $binding = NONE
            OR $binding.owner_key != $owner OR $binding.agent_id != $agent OR $binding.data != $before { THROW 'a2a_cancellation_unconfirmed'; };
        UPDATE type::record('a2a_contexts',$context) SET checkpoint_claim_fence=$nonce;
        IF (SELECT * FROM type::record('checkpoint_resume_claims',$claim_key))[0] != NONE
            OR (SELECT VALUE data FROM (SELECT data, encoding::json::decode(data) AS claim FROM checkpoint_resume_claims WHERE owner_key=$owner)
                WHERE claim.continuation_run_id=$run LIMIT 1)[0] != NONE { THROW 'a2a_cancellation_unconfirmed'; };
        LET $observed = SNAPSHOT;
        IF $observed != $snapshot OR (SELECT VALUE data FROM agent_threads WHERE root_run_id=$run ORDER BY data) != $raw_threads {
            THROW 'a2a_cancellation_unconfirmed';
        };
        FOR $change IN $history_changes {
            LET $old = (SELECT * FROM type::record('durable_run_records',$change.key))[0];
            IF $old = NONE OR $old.owner_key != $history_owner OR $old.run_id != $change.run
                OR $old.revision + 1 != $change.revision OR $old.data != $change.before {
                THROW 'a2a_cancellation_unconfirmed';
            };
            UPDATE type::record('durable_run_records',$change.key) SET data=$change.after,revision=$change.revision;
        };
        FOR $change IN $changes {
            LET $old = (SELECT * FROM type::record('agent_threads',$change.key))[0];
            IF $old = NONE OR $old.owner_id != $user OR $old.root_run_id != $run OR $old.data != $change.before {
                THROW 'a2a_cancellation_unconfirmed';
            };
            IF $change.update {
                UPDATE type::record('agent_threads',$change.key) CONTENT $change.payload;
            } ELSE {
                UPDATE type::record('agent_threads',$change.key) SET spawn_fence += 1;
            };
        };
        UPDATE checkpoint_resume_envelopes SET cancelled=true WHERE owner_key=$owner AND source_run_id=$run;
        UPDATE type::record('a2a_bindings',$key) SET data=$after,context_closed=true;
        COMMIT TRANSACTION;".replace("SNAPSHOT", &snapshot_query);
    let mut response = store.db.query(query)
        .bind(("epoch_id", epoch.to_owned())).bind(("key", before.storage_key()))
        .bind(("context", A2aBinding::storage_key_for(owner, agent, &before.context_id)))
        .bind(("nonce", uuid::Uuid::new_v4().to_string())).bind(("agent", agent.to_owned()))
        .bind(("before", before_raw)).bind(("after", serde_json::to_string(&after)?))
        .bind(("claim_key", tenant_storage_key(owner, &before.run_id)))
        .bind(("owner", owner.to_owned())).bind(("user", user.to_owned())).bind(("run", before.run_id.clone()))
        .bind(("runs", runs)).bind(("raw_threads", raw_threads)).bind(("snapshot", serde_json::to_value(snapshot)?))
        .bind(("history_owner", history_owner.to_owned())).bind(("history_changes", history_changes))
        .bind(("changes", changes)).await?;
    let errors = response.take_errors();
    if errors.values().any(|error| error.to_string().contains("a2a_cancellation_unconfirmed")) { return Ok(None); }
    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) { return Err(error.into()); }
    Ok(Some(after))
}
