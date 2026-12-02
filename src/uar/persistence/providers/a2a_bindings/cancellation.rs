//! Evidence shared by the two durable cold-cancellation transactions.

use std::collections::BTreeMap;

use crate::uar::{
    api::a2a::{contract::UAR_CLEANUP_CLOSED_METADATA, durable::A2aBinding, types::TaskState},
    domain::runs::{Run, RunStatus},
    persistence::{agent_threads::{PersistedAgentThread, next_record}, run_history::{RunHistoryEvent, RunHistoryRecord, compatible_terminals}},
    runtime::thread::{AgentThreadResult, AgentThreadStatus},
};

pub(super) fn closure(before: &A2aBinding) -> anyhow::Result<Option<A2aBinding>> {
    let Some(epoch) = &before.runtime_epoch else { return Ok(None); };
    if !before.cancellation_requested || before.context_closed()
        || (before.contract.is_some() && before.usage_run_id.as_ref() != Some(&before.run_id))
    {
        return Ok(None);
    }
    let mut after = before.clone();
    after.revision = after.revision.checked_add(1).ok_or_else(|| anyhow::anyhow!("A2A revision exhausted"))?;
    after.task.status.state = TaskState::Canceled;
    after.task.status.timestamp = Some(chrono::Utc::now().to_rfc3339());
    after.task.status.message = None;
    for key in ["execution_unconfirmed", "cleanup_unconfirmed", "context_unconfirmed"] {
        after.task.metadata.remove(key);
    }
    after.task.metadata.insert("uar.cancellation_excluded_epoch".into(), serde_json::json!(epoch));
    after.task.metadata.insert(UAR_CLEANUP_CLOSED_METADATA.into(), serde_json::json!(true));
    before.validate_transition(&after)?;
    Ok(after.settled_projection().then_some(after))
}

pub(super) struct Changes {
    pub(super) threads: Vec<PersistedAgentThread>,
    pub(super) histories: Vec<RunHistoryRecord>,
}

pub(super) fn changes(binding: &A2aBinding, user: &str, history_owner: &str,
    threads: &[PersistedAgentThread], histories: &BTreeMap<String, RunHistoryRecord>, events: &[RunHistoryEvent])
    -> anyhow::Result<Option<Changes>>
{
    let session = format!("a2a-context-{}", A2aBinding::storage_key_for(
        &binding.owner_key, &binding.agent_id, &binding.context_id));
    // This path is reached after dispatch admission. An absent native root
    // could still receive its first queued history write after epoch closure.
    if !histories.contains_key(&binding.run_id) { return Ok(None); }
    let mut history_updates = Vec::new();

    for (id, record) in histories {
        let run: Run = serde_json::from_value(record.run.clone())?;
        if record.revision == 0 || record.owner_key.as_deref() != Some(history_owner) || &record.run_id != id
            || &run.run_id != id || run.user_id.as_deref() != Some(user)
        {
            return Ok(None);
        }
        let desired = if id == &binding.run_id {
            if run.agent_id != binding.agent_id || run.conversation_id.as_ref() != Some(&session)
                || matches!(run.status, RunStatus::Done | RunStatus::Error)
            {
                return Ok(None);
            }
            RunStatus::Cancelled
        } else {
            let mut matches = threads.iter().filter(|row| row.thread.run_id.as_ref() == Some(id));
            let Some(row) = matches.next() else { return Ok(None); };
            if matches.next().is_some() || row.thread.parent_thread_id.is_none()
                || row.thread.remote.is_some() || run.agent_id != row.thread.artifact_id
                || run.conversation_id.as_ref() != Some(&row.thread.thread_id)
            {
                return Ok(None);
            }
            match row.thread.result {
                Some(AgentThreadResult::Completed { .. }) => RunStatus::Done,
                Some(AgentThreadResult::Failed { .. }) => RunStatus::Error,
                Some(AgentThreadResult::Yielded { .. }) => return Ok(None),
                Some(AgentThreadResult::Cancelled) | None => RunStatus::Cancelled,
            }
        };
        if (matches!(run.status, RunStatus::Done | RunStatus::Error | RunStatus::Cancelled) && run.status != desired)
            || !compatible_terminals(&run, &desired, events)
        {
            return Ok(None);
        }
        // Advancing even an already terminal record also fences delayed native
        // events against this exact decision. Never synthesize a missing cursor.
        let mut next = record.clone();
        next.run["status"] = serde_json::to_value(desired)?;
        next.revision = next.revision.checked_add(1).ok_or_else(|| anyhow::anyhow!("Run history revision exhausted"))?;
        i64::try_from(next.revision)?;
        history_updates.push(next);
    }
    let mut root_id = None;
    let mut updates = Vec::new();
    for row in threads {
        row.validate(user)?;
        let thread = &row.thread;
        if thread.root_run_id != binding.run_id { return Ok(None); }
        if thread.parent_thread_id.is_none() {
            if root_id.replace(&thread.thread_id).is_some() || thread.artifact_id != binding.agent_id
                || thread.run_id.as_ref() != Some(&binding.run_id)
                || matches!(thread.result, Some(AgentThreadResult::Completed { .. } | AgentThreadResult::Failed { .. }))
            {
                return Ok(None);
            }
        }
        if thread.remote.is_some() && !matches!(thread.result,
            Some(AgentThreadResult::Completed { .. } | AgentThreadResult::Cancelled))
        {
            return Ok(None);
        }
        if let Some(AgentThreadResult::Failed { code, .. }) = &thread.result
            && (code.contains("unconfirmed") || code.contains("unknown") || code == "remote_receipt_invalid")
        {
            return Ok(None);
        }
        if matches!(thread.result, Some(AgentThreadResult::Yielded { .. })) { return Ok(None); }
        // A remote send can already be in flight before its first acknowledgment
        // populates thread.remote. A dispatched local child has an exact native
        // history row, whose revision also fences the old writer after closure.
        if thread.parent_thread_id.is_some() && thread.remote.is_none()
            && let Some(id) = &thread.run_id && !histories.contains_key(id)
        {
            return Ok(None);
        }
        if thread.status.is_terminal() { continue; }
        let mut next = thread.clone();
        next.status = AgentThreadStatus::Cancelled;
        next.result = Some(AgentThreadResult::Cancelled);
        next.updated_at = chrono::Utc::now();
        updates.push(next_record(user, row, row.revision, &next)?);
    }
    if threads.iter().any(|row| Some(&row.thread.root_thread_id) != root_id) { return Ok(None); }
    Ok(Some(Changes { threads: updates, histories: history_updates }))
}
