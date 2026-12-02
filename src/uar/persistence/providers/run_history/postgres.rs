use super::PostgresProvider;
use crate::uar::persistence::run_history::{RunHistoryEvent, RunHistoryRecord};
use sqlx::{PgConnection, Row};

pub(super) async fn upsert_record(store: &PostgresProvider, record: &RunHistoryRecord) -> anyhow::Result<()> {
    // Ordinary FIFO history writes use revision one. A cold cancellation
    // atomically advances the retained revision after excluding that writer.
    sqlx::query("INSERT INTO durable_run_records (key,owner_key,run_id,data,revision) VALUES ($1,$2,$3,$4,$5)
        ON CONFLICT (key) DO UPDATE SET owner_key=$2, run_id=$3, data=$4, revision=$5
        WHERE durable_run_records.revision <= EXCLUDED.revision")
        .bind(crate::uar::persistence::run_history::record_key(&record.run_id))
        .bind(&record.owner_key)
        .bind(&record.run_id)
        .bind(serde_json::to_value(record)?)
        .bind(record.revision as i64)
        .execute(&store.pool).await?;
    Ok(())
}

pub(super) async fn load_record(store: &PostgresProvider, run_id: &str) -> anyhow::Result<Option<RunHistoryRecord>> {
    let row = sqlx::query("SELECT data FROM durable_run_records WHERE key=$1")
        .bind(crate::uar::persistence::run_history::record_key(run_id))
        .fetch_optional(&store.pool).await?;
    row.map(|row| Ok(serde_json::from_value(row.try_get("data")?)?)).transpose()
}

pub(super) async fn terminal_events(db: &mut PgConnection, runs: &[String]) -> anyhow::Result<Vec<RunHistoryEvent>> {
    let rows = sqlx::query("SELECT key,run_id,event_id,data FROM durable_run_events
        WHERE run_id=ANY($1) AND data->'event'->>'type' IN ('Error','RunDone','RunDoneWithUsage','Cancelled')
        ORDER BY run_id,event_id")
        .bind(runs).fetch_all(db).await?;
    rows.into_iter().map(|row| {
        let event: RunHistoryEvent = serde_json::from_value(row.try_get("data")?)?;
        anyhow::ensure!(row.try_get::<String, _>("run_id")? == event.run_id
            && row.try_get::<i64, _>("event_id")? == i64::try_from(event.event_id)?
            && row.try_get::<String, _>("key")? == crate::uar::persistence::run_history::event_key(&event.run_id, event.event_id),
            "native_event_correlation_conflict");
        Ok(event)
    }).collect()
}

pub(super) async fn append_event(store: &PostgresProvider, event: &RunHistoryEvent) -> anyhow::Result<()> {
    use crate::uar::persistence::run_history::{accept_late_terminal, event_key, needs_terminal_fence, record_key};
    let append = sqlx::query("INSERT INTO durable_run_events (key,run_id,event_id,data) VALUES ($1,$2,$3,$4)
        ON CONFLICT (key) DO UPDATE SET data=$4")
        .bind(event_key(&event.run_id, event.event_id)).bind(&event.run_id)
        .bind(i64::try_from(event.event_id)?).bind(serde_json::to_value(event)?);
    if !needs_terminal_fence(event) {
        append.execute(&store.pool).await?;
        return Ok(());
    }
    let mut tx = store.pool.begin().await?;
    let row = sqlx::query("SELECT revision,data FROM durable_run_records WHERE key=$1 AND run_id=$2 FOR UPDATE")
        .bind(record_key(&event.run_id)).bind(&event.run_id).fetch_one(&mut *tx).await?;
    let history: RunHistoryRecord = serde_json::from_value(row.try_get("data")?)?;
    anyhow::ensure!(history.run_id == event.run_id && row.try_get::<i64, _>("revision")? == i64::try_from(history.revision)?,
        "native_event_correlation_conflict");
    if history.revision > 1 {
        let retained = terminal_events(&mut tx, std::slice::from_ref(&event.run_id)).await?;
        accept_late_terminal(&history, event, retained)?;
    }
    append.execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn load_events(store: &PostgresProvider, run_id: &str) -> anyhow::Result<Vec<RunHistoryEvent>> {
    sqlx::query("SELECT data FROM durable_run_events WHERE run_id=$1 ORDER BY event_id ASC")
        .bind(run_id).fetch_all(&store.pool).await?.into_iter()
        .map(|row| Ok(serde_json::from_value(row.try_get("data")?)?)).collect()
}
