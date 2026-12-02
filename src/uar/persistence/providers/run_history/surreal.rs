use super::SurrealDbProvider;
use surrealdb::types::SurrealValue;
use crate::uar::persistence::run_history::{RunHistoryEvent, RunHistoryRecord};

pub(super) async fn upsert_record(
    store: &SurrealDbProvider,
    record: &RunHistoryRecord,
) -> anyhow::Result<()> {
    anyhow::ensure!(store.durable_instances, "durable_run_history_unsupported");
    // Preserve the revision committed by cold cancellation if the old
    // producer's queued history write arrives after the exclusion.
    store.db.query("BEGIN TRANSACTION;
        LET $old = (SELECT * FROM type::record('durable_run_records',$key))[0];
        IF $old = NONE OR $old.revision <= $revision {
            UPSERT type::record('durable_run_records',$key) SET owner_key=$owner_key, run_id=$run_id,
                conversation_id=$conversation_id, data=$data, revision=$revision;
        };
        COMMIT TRANSACTION;")
        .bind(("key", crate::uar::persistence::run_history::record_key(&record.run_id)))
        .bind(("owner_key", record.owner_key.clone()))
        .bind(("run_id", record.run_id.clone()))
        .bind(("conversation_id",record.run.get("conversation_id").and_then(serde_json::Value::as_str).map(str::to_owned)))
        .bind(("data", serde_json::to_string(record)?))
        .bind(("revision", record.revision as i64)).await?.check()?;
    Ok(())
}

pub(super) async fn load_record(
    store: &SurrealDbProvider,
    run_id: &str,
) -> anyhow::Result<Option<RunHistoryRecord>> {
    anyhow::ensure!(store.durable_instances, "durable_run_history_unsupported");
    let mut response = store
        .db
        .query("SELECT VALUE data FROM type::record('durable_run_records',$key)")
        .bind((
            "key",
            crate::uar::persistence::run_history::record_key(run_id),
        ))
        .await?
        .check()?;
    let rows: Vec<String> = response.take(0)?;
    rows.first()
        .map(|row| Ok(serde_json::from_str(row)?))
        .transpose()
}

// Legacy rows retain the complete normalized event as a string.
pub(super) const TERMINAL_ROWS: &str = "(SELECT source_key,run_id,event_id,data FROM
    (SELECT record::id(id) AS source_key,run_id,event_id,data,encoding::json::decode(data) AS archive
        FROM durable_run_events WHERE run_id IN $runs)
    WHERE archive.event.type IN ['Error','RunDone','RunDoneWithUsage','Cancelled'] ORDER BY run_id,event_id)";

#[derive(serde::Serialize, serde::Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
pub(super) struct ArchivedTerminal {
    source_key: String,
    run_id: String,
    event_id: i64,
    data: String,
}

impl ArchivedTerminal {
    pub(super) fn event(&self) -> anyhow::Result<RunHistoryEvent> {
        let event: RunHistoryEvent = serde_json::from_str(&self.data)?;
        anyhow::ensure!(self.run_id == event.run_id && self.event_id == i64::try_from(event.event_id)?
            && self.source_key == crate::uar::persistence::run_history::event_key(&event.run_id, event.event_id),
            "native_event_correlation_conflict");
        Ok(event)
    }
}

pub(super) async fn append_event(store: &SurrealDbProvider, event: &RunHistoryEvent) -> anyhow::Result<()> {
    use crate::uar::persistence::run_history::{accept_late_terminal, event_key, needs_terminal_fence, record_key};
    anyhow::ensure!(store.durable_instances, "durable_run_history_unsupported");
    let append = "UPSERT type::record('durable_run_events',$key) SET run_id=$run_id, event_id=$event_id, data=$data";
    let key = event_key(&event.run_id, event.event_id);
    let event_id = i64::try_from(event.event_id)?;
    let data = serde_json::to_string(event)?;
    if !needs_terminal_fence(event) {
        store.db.query(append).bind(("key", key)).bind(("run_id", event.run_id.clone()))
            .bind(("event_id", event_id)).bind(("data", data)).await?.check()?;
        return Ok(());
    }
    let history = load_record(store, &event.run_id).await?
        .ok_or_else(|| anyhow::anyhow!("native_terminal_history_missing"))?;
    anyhow::ensure!(history.run_id == event.run_id, "native_event_correlation_conflict");
    let runs = vec![event.run_id.clone()];
    let retained: Vec<ArchivedTerminal> = if history.revision > 1 {
        let mut response = store.db.query(format!("RETURN {TERMINAL_ROWS};")).bind(("runs", runs.clone())).await?.check()?;
        let rows: Vec<ArchivedTerminal> = response.take(0)?;
        let events = rows.iter().map(ArchivedTerminal::event).collect::<anyhow::Result<_>>()?;
        accept_late_terminal(&history, event, events)?;
        rows
    } else { Vec::new() };
    let query = format!("BEGIN TRANSACTION;
        LET $history = (SELECT * FROM type::record('durable_run_records',$record))[0];
        IF $history = NONE OR $history.run_id != $run_id OR $history.revision != $revision {{
            THROW 'native_terminal_history_changed';
        }};
        IF $revision > 1 AND ($history.data != $history_data OR {TERMINAL_ROWS} != $retained) {{
            THROW 'native_terminal_history_changed';
        }};
        UPDATE type::record('durable_run_records',$record) SET terminal_event_fence=$nonce;
        {append};
        COMMIT TRANSACTION;");
    store.db.query(query).bind(("record", record_key(&event.run_id)))
        .bind(("revision", i64::try_from(history.revision)?)).bind(("history_data", serde_json::to_string(&history)?))
        .bind(("runs", runs)).bind(("retained", serde_json::to_value(retained)?))
        .bind(("nonce", uuid::Uuid::new_v4().to_string()))
        .bind(("key", key)).bind(("run_id", event.run_id.clone())).bind(("event_id", event_id))
        .bind(("data", data)).await?.check()?;
    Ok(())
}

pub(super) async fn load_events(
    store: &SurrealDbProvider,
    run_id: &str,
) -> anyhow::Result<Vec<RunHistoryEvent>> {
    anyhow::ensure!(store.durable_instances, "durable_run_history_unsupported");
    let mut response = store
        .db
        .query(
            "SELECT VALUE data FROM durable_run_events WHERE run_id=$run_id ORDER BY event_id ASC",
        )
        .bind(("run_id", run_id.to_owned()))
        .await?
        .check()?;
    let rows: Vec<String> = response.take(0)?;
    rows.iter()
        .map(|row| Ok(serde_json::from_str(row)?))
        .collect()
}
