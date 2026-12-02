use super::SurrealDbProvider;
use crate::uar::persistence::approval_decisions::{ApprovalRecord, ApprovalState};

pub(super) async fn create(store: &SurrealDbProvider, record: &ApprovalRecord) -> anyhow::Result<()> {
    anyhow::ensure!(record.state == ApprovalState::Pending && record.decision.is_none() && record.shutdown_preserved_at.is_none(), "New approval must be pending");
    store.db.query("CREATE type::record('approval_records', $key) CONTENT $payload")
        .bind(("key", record.storage_key()))
        .bind(("payload", serde_json::json!({"owner_key": record.owner_key, "root_run_id": record.root_run_id,
            "state": "pending", "data": serde_json::to_string(record)?})))
        .await?.check()?;
    Ok(())
}

pub(super) async fn transition(store: &SurrealDbProvider, before: &ApprovalRecord, after: &ApprovalRecord) -> anyhow::Result<bool> {
    before.validate_transition(after)?;
    let after_json = serde_json::to_string(after)?;
    let status = if after.state == ApprovalState::Pending { "pending" } else { "resolved" };
    let mut response = store.db.query("UPDATE type::record('approval_records', $key) SET state = $status,
        data = IF $human AND <datetime>$expires <= time::now() { $expired } ELSE { $after }
        WHERE state = 'pending' AND data = $before AND ($status != 'pending' OR <datetime>$expires > time::now()) RETURN VALUE data")
        .bind(("status", status))
        .bind(("key", before.storage_key())).bind(("before", serde_json::to_string(before)?))
        .bind(("after", after_json.clone())).bind(("expired", serde_json::to_string(&before.expire())?))
        .bind(("expires", before.expires_at.to_rfc3339()))
        .bind(("human", matches!(after.state, ApprovalState::Approved | ApprovalState::Denied)))
        .await?.check()?;
    let rows: Vec<String> = response.take(0)?;
    Ok(rows.len() == 1 && rows[0] == after_json)
}

pub(super) async fn issuer_excluded(store: &SurrealDbProvider, record: &ApprovalRecord) -> anyhow::Result<bool> {
    if !store.durable_instances || record.state != ApprovalState::Pending || record.decision.is_some()
        || !uuid::Uuid::parse_str(&record.issuer_id).is_ok_and(|id| id.to_string() == record.issuer_id)
    {
        return Ok(false);
    }
    // Closed epochs never reopen. Bind that exact issuer before comparing the
    // pending record. A concurrent decision must still win the existing CAS.
    let mut epoch = store.db.query("SELECT VALUE state FROM type::record('checkpoint_runtime_epochs',$issuer)
        WHERE epoch=$issuer AND excluded_at!=NONE AND (state='orderly_excluded' OR
            (state='supervisor_excluded' AND exclusion_id!=NONE))")
        .bind(("issuer", record.issuer_id.clone())).await?.check()?;
    let states: Vec<String> = epoch.take(0)?;
    if states.len() != 1 { return Ok(false); }
    let data = serde_json::to_string(record)?;
    let mut current = store.db.query("SELECT VALUE data FROM type::record('approval_records',$key)
        WHERE owner_key=$owner AND root_run_id=$run AND state='pending' AND data=$data")
        .bind(("key", record.storage_key())).bind(("owner", record.owner_key.clone()))
        .bind(("run", record.root_run_id.clone())).bind(("data", data.clone())).await?.check()?;
    let rows: Vec<String> = current.take(0)?;
    Ok(rows == [data])
}

pub(super) async fn list(store: &SurrealDbProvider, owner: &str, run: &str) -> anyhow::Result<Vec<ApprovalRecord>> {
    let mut response = store.db.query("SELECT VALUE data FROM approval_records WHERE owner_key = $owner AND root_run_id = $run")
        .bind(("owner", owner.to_owned())).bind(("run", run.to_owned())).await?.check()?;
    let rows: Vec<String> = response.take(0)?;
    rows.into_iter().map(|row| Ok(serde_json::from_str(&row)?)).collect()
}
