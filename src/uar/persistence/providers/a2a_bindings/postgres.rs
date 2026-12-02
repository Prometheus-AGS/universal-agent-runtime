use super::PostgresProvider;
use crate::uar::api::a2a::durable::A2aBinding;
use sqlx::Row;

pub(super) async fn create(store: &PostgresProvider, record: &A2aBinding) -> anyhow::Result<bool> {
    record.validate()?;
    anyhow::ensure!(record.revision == 1, "Initial A2A revision must be one");
    let mut transaction = store.pool.begin().await?;
    let slot = sqlx::query("INSERT INTO a2a_contexts (owner_key,agent_id,context_id,task_id) VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING")
        .bind(&record.owner_key).bind(&record.agent_id).bind(&record.context_id).bind(&record.task_id)
        .execute(&mut *transaction).await?;
    let current = sqlx::query("SELECT task_id FROM a2a_contexts WHERE owner_key=$1 AND agent_id=$2 AND context_id=$3 FOR UPDATE")
        .bind(&record.owner_key).bind(&record.agent_id).bind(&record.context_id)
        .fetch_one(&mut *transaction).await?;
    if slot.rows_affected() == 0 {
        let task_id: String = current.try_get("task_id")?;
        let previous = sqlx::query("SELECT data FROM a2a_bindings WHERE owner_key=$1 AND agent_id=$2 AND task_id=$3")
            .bind(&record.owner_key).bind(&record.agent_id).bind(task_id).fetch_optional(&mut *transaction).await?;
        let previous: Option<A2aBinding> = previous.map(|row| Ok::<_, anyhow::Error>(serde_json::from_value(row.try_get("data")?)?)).transpose()?;
        if !previous.as_ref().is_some_and(A2aBinding::context_closed) {
            transaction.rollback().await?;
            return Ok(false);
        }
    }
    let result = sqlx::query("INSERT INTO a2a_bindings (owner_key, agent_id, task_id, data) VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING")
        .bind(&record.owner_key).bind(&record.agent_id).bind(&record.task_id)
        .bind(serde_json::to_value(record)?).execute(&mut *transaction).await?;
    if result.rows_affected() != 1 { transaction.rollback().await?; return Ok(false); }
    sqlx::query("UPDATE a2a_contexts SET task_id=$4 WHERE owner_key=$1 AND agent_id=$2 AND context_id=$3")
        .bind(&record.owner_key).bind(&record.agent_id).bind(&record.context_id).bind(&record.task_id)
        .execute(&mut *transaction).await?;
    transaction.commit().await?;
    Ok(true)
}

pub(super) async fn load(store: &PostgresProvider, owner: &str, agent: &str, task: &str) -> anyhow::Result<Option<A2aBinding>> {
    let row = sqlx::query("SELECT data FROM a2a_bindings WHERE owner_key=$1 AND agent_id=$2 AND task_id=$3")
        .bind(owner).bind(agent).bind(task).fetch_optional(&store.pool).await?;
    row.map(|row| {
        let record: A2aBinding = serde_json::from_value(row.try_get("data")?)?;
        record.validate()?;
        anyhow::ensure!(record.owner_key == owner && record.agent_id == agent && record.task_id == task, "A2A persisted scope mismatch");
        Ok(record)
    }).transpose()
}

pub(super) async fn load_context(store: &PostgresProvider, owner: &str, agent: &str, context: &str) -> anyhow::Result<Option<A2aBinding>> {
    let row = sqlx::query("SELECT c.task_id, b.data FROM a2a_contexts c
        LEFT JOIN a2a_bindings b USING (owner_key, agent_id, task_id)
        WHERE c.owner_key=$1 AND c.agent_id=$2 AND c.context_id=$3")
        .bind(owner).bind(agent).bind(context).fetch_optional(&store.pool).await?;
    row.map(|row| {
        let record: A2aBinding = serde_json::from_value(row.try_get("data")?)?;
        record.validate()?;
        anyhow::ensure!(record.owner_key == owner && record.agent_id == agent && record.context_id == context
            && record.task_id == row.try_get::<String, _>("task_id")?, "A2A context binding mismatch");
        Ok(record)
    }).transpose()
}

pub(super) async fn transition(store: &PostgresProvider, before: &A2aBinding, after: &A2aBinding) -> anyhow::Result<bool> {
    before.validate_transition(after)?;
    let update = sqlx::query("UPDATE a2a_bindings SET data=$4 WHERE owner_key=$1 AND agent_id=$2 AND task_id=$3 AND data=$5")
        .bind(&before.owner_key).bind(&before.agent_id).bind(&before.task_id)
        .bind(serde_json::to_value(after)?).bind(serde_json::to_value(before)?);
    if before.run_id != after.run_id && before.context_closed() {
        let mut transaction = store.pool.begin().await?;
        // New-task admission takes this same lock before replacing the slot.
        let current: Option<String> = sqlx::query_scalar("SELECT task_id FROM a2a_contexts
            WHERE owner_key=$1 AND agent_id=$2 AND context_id=$3 FOR UPDATE")
            .bind(&before.owner_key).bind(&before.agent_id).bind(&before.context_id)
            .fetch_optional(&mut *transaction).await?;
        if current.as_deref() != Some(before.task_id.as_str()) {
            transaction.rollback().await?;
            return Ok(false);
        }
        let result = update.execute(&mut *transaction).await?;
        transaction.commit().await?;
        return Ok(result.rows_affected() == 1);
    }
    Ok(update.execute(&store.pool).await?.rows_affected() == 1)
}

pub(super) async fn list(store: &PostgresProvider, owner: &str, agent: &str) -> anyhow::Result<Vec<A2aBinding>> {
    let rows = sqlx::query("SELECT data FROM a2a_bindings WHERE owner_key=$1 AND agent_id=$2 ORDER BY task_id")
        .bind(owner).bind(agent).fetch_all(&store.pool).await?;
    rows.into_iter().map(|row| {
        let record: A2aBinding = serde_json::from_value(row.try_get("data")?)?;
        record.validate()?;
        anyhow::ensure!(record.owner_key == owner && record.agent_id == agent, "A2A persisted scope mismatch");
        Ok(record)
    }).collect()
}

pub(super) async fn reconcile_cancellation(store: &PostgresProvider, owner: &str, user: &str,
    history_owner: &str, agent: &str, task: &str) -> anyhow::Result<Option<A2aBinding>>
{
    use crate::uar::persistence::{agent_threads::PersistedAgentThread, checkpoint_resume::CheckpointResumeError,
        providers::a2a_cancellation, run_history::{RunHistoryRecord, record_key}};
    use super::checkpoint_records::{EffectScope, lock_epoch};

    let Some(before) = load(store, owner, agent, task).await? else { return Ok(None); };
    let Some(after) = a2a_cancellation::closure(&before)? else { return Ok(None); };
    let Some(epoch) = before.runtime_epoch.as_deref() else { return Ok(None); };
    let run = &before.run_id;
    let mut tx = store.pool.begin().await?;
    super::checkpoint_records::lock_source_slot(&mut tx, owner, run).await?;
    if !matches!(lock_epoch(&mut tx, epoch, false).await?.as_deref(),
        Some("orderly_excluded" | "supervisor_excluded")) { return Ok(None); }

    // Context replacement and reopening take the slot before the binding.
    let current: Option<String> = sqlx::query_scalar("SELECT task_id FROM a2a_contexts
        WHERE owner_key=$1 AND agent_id=$2 AND context_id=$3 FOR UPDATE")
        .bind(owner).bind(agent).bind(&before.context_id).fetch_optional(&mut *tx).await?;
    if current.as_deref() != Some(task) { return Ok(None); }
    let locked: Option<serde_json::Value> = sqlx::query_scalar("SELECT data FROM a2a_bindings
        WHERE owner_key=$1 AND agent_id=$2 AND task_id=$3 FOR UPDATE")
        .bind(owner).bind(agent).bind(task).fetch_optional(&mut *tx).await?;
    let Some(raw) = locked else { return Ok(None); };
    let binding: A2aBinding = serde_json::from_value(raw.clone())?;
    if serde_json::to_value(binding)? != serde_json::to_value(&before)? { return Ok(None); }

    // The slot also serializes an incoming claim from a different source whose
    // A2A reservation already points here. Read its committed state after it.
    let claimed: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM checkpoint_resume_claims
        WHERE owner_key=$1 AND (source_run_id=$2 OR data::jsonb->>'continuation_run_id'=$2))")
        .bind(owner).bind(run).fetch_one(&mut *tx).await?;
    if claimed { return Ok(None); }

    // Child creation locks the root before inserting the child. A separate
    // statement after obtaining that lock sees children admitted while we waited.
    sqlx::query("SELECT thread_id FROM agent_threads WHERE owner_id=$1 AND root_run_id=$2
        AND parent_thread_id IS NULL FOR UPDATE")
        .bind(user).bind(run).fetch_all(&mut *tx).await?;
    let mut threads = Vec::new();
    let mut runs = std::collections::BTreeSet::from([run.clone()]);
    for row in sqlx::query("SELECT owner_id, thread_id, revision, data FROM agent_threads
        WHERE root_run_id=$1 ORDER BY owner_id, thread_id FOR UPDATE")
        .bind(run).fetch_all(&mut *tx).await?
    {
        let record: PersistedAgentThread = serde_json::from_value(row.try_get("data")?)?;
        if row.try_get::<String, _>("owner_id")? != user
            || row.try_get::<String, _>("thread_id")? != record.thread.thread_id
            || i64::try_from(record.revision)? != row.try_get::<i64, _>("revision")?
        {
            return Ok(None);
        }
        if let Some(id) = &record.thread.run_id { runs.insert(id.clone()); }
        threads.push(record);
    }
    let runs: Vec<_> = runs.into_iter().collect();
    let mut histories = std::collections::BTreeMap::new();
    let mut history_bytes = std::collections::BTreeMap::new();
    let history_keys: Vec<_> = runs.iter().map(|id| record_key(id)).collect();
    for row in sqlx::query("SELECT key, owner_key, run_id, revision, data FROM durable_run_records
        WHERE key=ANY($1) AND owner_key=$2 ORDER BY key FOR UPDATE")
        .bind(&history_keys).bind(history_owner).fetch_all(&mut *tx).await?
    {
        let id: String = row.try_get("run_id")?;
        let raw_history: serde_json::Value = row.try_get("data")?;
        let history: RunHistoryRecord = serde_json::from_value(raw_history.clone())?;
        if row.try_get::<String, _>("key")? != record_key(&id) || !runs.contains(&id)
            || row.try_get::<Option<String>, _>("owner_key")?.as_deref() != Some(history_owner)
            || i64::try_from(history.revision)? != row.try_get::<i64, _>("revision")?
            || histories.insert(id.clone(), history).is_some()
        {
            return Ok(None);
        }
        history_bytes.insert(id, raw_history);
    }
    let owned_runs: Vec<_> = histories.keys().cloned().collect();
    let events = super::run_history::terminal_events(&mut tx, &owned_runs).await?;
    let Some(changes) = a2a_cancellation::changes(&before, user, history_owner, &threads, &histories, &events)?
        else { return Ok(None); };
    let caller_tools: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM client_tool_continuations
        WHERE source_run_id=ANY($1))")
        .bind(&runs).fetch_one(&mut *tx).await?;
    if caller_tools { return Ok(None); }
    let scope = EffectScope { epoch, run, subject: user, owner, team_owner: None };
    match scope.require_settled(&mut tx, &runs, None, false, true).await {
        Ok(_) => {}
        Err(error) if matches!(error.downcast_ref::<CheckpointResumeError>(),
            Some(CheckpointResumeError::PredecessorUncertain)) => return Ok(None),
        Err(error) => return Err(error),
    }

    for next in changes.histories {
        let before_data = history_bytes.get(&next.run_id).ok_or_else(|| anyhow::anyhow!("Missing locked native history"))?;
        let updated = sqlx::query("UPDATE durable_run_records SET data=$1, revision=$2
            WHERE key=$3 AND owner_key=$4 AND run_id=$5 AND revision=$2-1 AND data=$6")
            .bind(serde_json::to_value(&next)?).bind(i64::try_from(next.revision)?)
            .bind(record_key(&next.run_id)).bind(history_owner).bind(&next.run_id).bind(before_data)
            .execute(&mut *tx).await?;
        if updated.rows_affected() != 1 { return Ok(None); }
    }
    for next in changes.threads {
        let updated = sqlx::query("UPDATE agent_threads SET data=$1, revision=$2
            WHERE owner_id=$3 AND thread_id=$4 AND revision=$2-1")
            .bind(serde_json::to_value(&next)?).bind(i64::try_from(next.revision)?)
            .bind(user).bind(&next.thread.thread_id).execute(&mut *tx).await?;
        if updated.rows_affected() != 1 { return Ok(None); }
    }
    sqlx::query("UPDATE checkpoint_resume_envelopes SET cancelled=true WHERE owner_key=$1 AND source_run_id=$2")
        .bind(owner).bind(run).execute(&mut *tx).await?;
    let updated = sqlx::query("UPDATE a2a_bindings SET data=$4 WHERE owner_key=$1 AND agent_id=$2
        AND task_id=$3 AND data=$5")
        .bind(owner).bind(agent).bind(task).bind(serde_json::to_value(&after)?).bind(raw)
        .execute(&mut *tx).await?;
    if updated.rows_affected() != 1 { return Ok(None); }
    tx.commit().await?;
    Ok(Some(after))
}
