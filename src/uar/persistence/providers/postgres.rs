#[path = "client_tools/postgres.rs"]
mod client_tools;
use crate::uar::persistence::knowledge_namespace::KnowledgeNamespace;
#[path = "a2a_bindings/postgres.rs"]
mod a2a_bindings;
#[path = "agui_runs/postgres.rs"]
mod agui_runs;
#[path = "checkpoint_records/postgres.rs"]
mod checkpoint_records;
use crate::uar::persistence::checkpoint_resume::{
    CheckpointClaimOutcome, CheckpointContinuationClaim, CheckpointResumeEnvelope,
};
use crate::uar::runtime::supervisor::{SupervisorChallenge, SupervisorRegistration, VerifiedSupervisorExclusion};
#[path = "run_history/postgres.rs"]
mod run_history;
#[path = "mcp_elicitations/postgres.rs"]
mod mcp_elicitations;
#[path = "accounting/postgres.rs"]
mod accounting_records;
#[path = "accounting_remote_grants/postgres.rs"]
mod accounting_remote_grants;
use crate::uar::persistence::accounting;
#[path = "ingestion_records/postgres.rs"]
mod ingestion_records;
use crate::uar::persistence::ingestion_records::{IngestionJob, IngestionPublication};
#[path = "approval_records/postgres.rs"]
mod approval_records;
use crate::uar::persistence::approval_decisions::ApprovalRecord;
use crate::session::Session;
use crate::uar::a2ui::presentations::{Presentation, PresentationDraft};
use crate::uar::domain::knowledge::{
    DocumentStatus, KnowledgeBase, KnowledgeChunk, KnowledgeDocument, KnowledgeMatch,
};
use crate::uar::domain::policy::ConversationPolicyRecord;
use crate::uar::domain::prompt_caching::UserPromptCachingSettings;
use crate::uar::domain::skills::{Skill, SkillMatch};
use crate::uar::persistence::{DurableStoreEligibility, PersistenceLayer};
use crate::uar::persistence::agent_threads::{
    self, AgentThreadStoreError, CanonicalReceiptStoreError, CanonicalToolReceipt,
    PersistedAgentThread,
};
use crate::uar::persistence::presentations::{self, PresentationStoreError};
use crate::uar::persistence::tool_admission::ToolAdmissionEvidence;
use crate::uar::runtime::thread::{AgentEdge, AgentThread};
use anyhow::Result;
use async_trait::async_trait;
use futures::FutureExt;
use pgvector::Vector;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use std::panic::AssertUnwindSafe;

/// `SELECT` over `settings` with `tail` appended. `updated_at` is surfaced only
/// for rows written through the API (`source = 'api'`), so the settings
/// manager's "has `updated_at`" ownership test matches the persisted provenance
/// exactly and a config-driven write can never look API-owned after a restart
/// (#389). A macro keeps the result a `&'static str`, the only form sqlx 0.9
/// accepts without an explicit `AssertSqlSafe`.
macro_rules! select_settings {
    ($tail:literal) => {
        concat!(
            "SELECT id, settings_type_id, name, key, data, parent_id, created_at, ",
            "CASE WHEN source = 'api' THEN updated_at END AS updated_at FROM settings ",
            $tail
        )
    };
}

#[derive(Debug)]
pub struct PostgresProvider {
    pool: PgPool,
    session_changes: tokio::sync::watch::Sender<u64>,
}

impl PostgresProvider {
    /// Upsert a skill with its embedding and the space that embedding belongs to.
    async fn write_skill(
        &self,
        skill: &Skill,
        embedding: &[f32],
        space: Option<&crate::uar::domain::knowledge::EmbeddingFingerprint>,
    ) -> Result<()> {
        // An EMPTY slice must become SQL NULL, not `'[]'::vector`.
        //
        // The column is `vector`, and pgvector rejects a zero-length
        // value outright:
        //
        //     ERROR:  vector must have at least 1 dimension
        //
        // A host with no embedding backend — the embedded/mobile case — calls
        // this with an empty slice by design: an embedding enriches vector
        // search, it is not a precondition for the skill existing. Writing
        // `'[]'` failed the whole INSERT, and because `SkillRegistry::register`
        // logs persist failures without propagating them, the skill vanished
        // silently. Measured: 0 rows in Postgres while memory and SurrealDB
        // held all 3.
        //
        // NULL is the correct representation of "not embedded yet": the column
        // is nullable, and vector search simply does not match the row until
        // something backfills it.
        let (embedding_vector, fingerprint) = skill_embedding_columns(embedding, space)?;
        let definition = serde_json::to_value(skill)?;

        sqlx::query(
            r"
            INSERT INTO skills (skill_id, name, description, definition, embedding, embedding_fingerprint, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, NOW(), NOW())
            ON CONFLICT (skill_id) DO UPDATE SET
                name = EXCLUDED.name,
                description = EXCLUDED.description,
                definition = EXCLUDED.definition,
                embedding = EXCLUDED.embedding,
                embedding_fingerprint = EXCLUDED.embedding_fingerprint,
                updated_at = NOW()
            ",
        )
        .bind(&skill.skill_id)
        .bind(&skill.title)
        .bind(&skill.description)
        .bind(definition)
        .bind(embedding_vector)
        .bind(fingerprint)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Insert a skill only when its ID is absent; an existing row is untouched.
    async fn insert_skill_if_absent(
        &self,
        skill: &Skill,
        embedding: &[f32],
        space: Option<&crate::uar::domain::knowledge::EmbeddingFingerprint>,
    ) -> Result<bool> {
        let (embedding_vector, fingerprint) = skill_embedding_columns(embedding, space)?;
        let definition = serde_json::to_value(skill)?;
        let result = sqlx::query(
            r"
            INSERT INTO skills (skill_id, name, description, definition, embedding, embedding_fingerprint, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, NOW(), NOW())
            ON CONFLICT (skill_id) DO NOTHING
            ",
        )
        .bind(&skill.skill_id)
        .bind(&skill.title)
        .bind(&skill.description)
        .bind(definition)
        .bind(embedding_vector)
        .bind(fingerprint)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Nearest-skill search over rows whose vector dimension equals the query's
    /// (the column is unconstrained, and pgvector cannot compare unequal
    /// dimensions). With a `space`, only vectors recorded in that exact space
    /// are compared.
    async fn search_skills_fenced(
        &self,
        query_vec: &[f32],
        limit: usize,
        space: Option<&crate::uar::domain::knowledge::EmbeddingFingerprint>,
    ) -> Result<Vec<SkillMatch>> {
        let dimensions = i32::try_from(query_vec.len())
            .map_err(|err| anyhow::anyhow!("query dimension exceeds i32: {err}"))?;
        let embedding_vector = Vector::from(query_vec.to_vec());
        let limit_i64 =
            i64::try_from(limit).map_err(|err| anyhow::anyhow!("limit exceeds i64: {err}"))?;
        let fingerprint = space.map(serde_json::to_value).transpose()?;

        let rows = sqlx::query(
            r"
            SELECT definition, 1 - (embedding <=> $1) as score
            FROM skills
            WHERE embedding IS NOT NULL
              AND vector_dims(embedding) = $3
              AND ($4::jsonb IS NULL OR embedding_fingerprint = $4::jsonb)
            ORDER BY embedding <=> $1
            LIMIT $2
            ",
        )
        .bind(embedding_vector) // bind $1
        .bind(limit_i64)
        .bind(dimensions)
        .bind(fingerprint)
        .fetch_all(&self.pool)
        .await?;

        let mut matches = Vec::new();
        for row in rows {
            let def_val: serde_json::Value = row.try_get("definition")?;
            let skill: Skill = serde_json::from_value(def_val)?;

            // Score might be f64 or f32. pgvector operator returns f64 usually.
            // 1 - distance.
            let score: f64 = row.try_get("score")?;

            matches.push(SkillMatch {
                skill,
                score: score as f32,
            });
        }
        Ok(matches)
    }

    /// Adopt a pre-partition session row under its canonical key so it can be
    /// loaded and deleted like any other. Recognised legacy keys are the bare
    /// session id (anonymous owner only) and `owner::session`. The stored
    /// owner and id are checked against the request before anything moves.
    async fn adopt_legacy_session(&self, owner_id: &str, id: &str) -> Result<Option<Session>> {
        let mut candidates = Vec::with_capacity(2);
        if owner_id == crate::session::ANONYMOUS_SESSION_OWNER {
            candidates.push(id.to_string());
        }
        candidates.push(legacy_session_storage_key(owner_id, id));
        for legacy_id in candidates {
            let Some(row) = sqlx::query("SELECT data FROM sessions WHERE id = $1")
                .bind(&legacy_id)
                .fetch_optional(&self.pool)
                .await?
            else {
                continue;
            };
            let value: serde_json::Value = row.try_get("data")?;
            let session: Session = serde_json::from_value(value)?;
            if session.owner_id() != owner_id || session.id() != id {
                continue;
            }
            self.save_session(&session).await?;
            sqlx::query("DELETE FROM sessions WHERE id = $1")
                .bind(&legacy_id)
                .execute(&self.pool)
                .await?;
            return Ok(Some(session));
        }
        Ok(None)
    }


    pub async fn new(connection_string: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(connection_string)
            .await?;

        Self::initialize_retained(pool).await
    }

    /// Keep the acquired pool under a detached initializer until it is either
    /// returned to startup or explicitly closed. Dropping the caller's wait
    /// must not turn a migration in flight into an unowned pool.
    async fn initialize_retained(pool: PgPool) -> Result<Self> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let initialized = AssertUnwindSafe(async {
                sqlx::migrate!("./migrations").run(&pool).await?;
                let (session_changes, _) = tokio::sync::watch::channel(0_u64);
                Ok::<_, anyhow::Error>(session_changes)
            })
            .catch_unwind()
            .await;

            let result = match initialized {
                Ok(Ok(session_changes)) => Ok(Self {
                    pool,
                    session_changes,
                }),
                Ok(Err(error)) => {
                    pool.close().await;
                    Err(error)
                }
                Err(_) => {
                    pool.close().await;
                    Err(anyhow::anyhow!(
                        "PostgreSQL provider initialization panicked after acquiring its pool"
                    ))
                }
            };

            // A canceled constructor waiter returns the undelivered provider
            // here. Closing it is an acknowledgement that the pool was never
            // transferred to the startup supervisor.
            if let Err(result) = sender.send(result) {
                if let Ok(provider) = result {
                    provider.pool.close().await;
                }
            }
        });

        receiver.await.map_err(|_| {
            anyhow::anyhow!(
                "PostgreSQL provider initializer ended before reporting whether its pool was released"
            )
        })?
    }

    pub fn get_pool(&self) -> &PgPool {
        &self.pool
    }

    /// Stage a change only while the durable default is still owned by YAML.
    pub(crate) async fn stage_config_default(
        pool: &PgPool,
        previous: &str,
        next: &str,
    ) -> Result<Option<(sqlx::Transaction<'static, sqlx::Postgres>, crate::uar::settings::Settings)>> {
        let mut transaction = pool.begin().await?;
        let row = sqlx::query(
            "UPDATE settings SET data = $1 WHERE key = 'llm.default_provider' \
             AND source = 'config' AND updated_at IS NULL AND data = $2 \
             RETURNING id, settings_type_id, name, key, data, parent_id, created_at, updated_at",
        )
        .bind(serde_json::json!(next))
        .bind(serde_json::json!(previous))
        .fetch_optional(&mut *transaction)
        .await?;
        match row {
            Some(row) => Ok(Some((transaction, pg_row_to_setting(row)?))),
            None => {
                transaction.rollback().await?;
                Ok(None)
            }
        }
    }
}

async fn insert_agent_thread(
    connection: &mut sqlx::PgConnection,
    record: &PersistedAgentThread,
) -> Result<()> {
    let thread = &record.thread;
    let inserted = sqlx::query(
        "INSERT INTO agent_threads
         (owner_id, thread_id, root_thread_id, root_run_id, parent_thread_id, canonical_path, revision, data)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
    ).bind(&thread.owner_id).bind(&thread.thread_id).bind(&thread.root_thread_id)
        .bind(&thread.root_run_id).bind(&thread.parent_thread_id).bind(&thread.canonical_path)
        .bind(record.revision as i64).bind(serde_json::to_value(record)?)
        .execute(connection).await?;
    if inserted.rows_affected() != 1 {
        return Err(AgentThreadStoreError::AlreadyExists.into());
    }
    Ok(())
}

#[async_trait]
impl PersistenceLayer for PostgresProvider {
    fn supports_durable_tool_receipts(&self) -> bool { true }
    fn supports_durable_client_tools(&self) -> bool { true }
    async fn create_client_tool_continuation(&self, row: &crate::uar::persistence::client_tools::ClientToolContinuation) -> Result<bool> { client_tools::create(self,row).await }
    async fn load_client_tool_continuation(&self, owner: &str, tenant: Option<&str>, agent: &str, batch: &str) -> Result<Option<crate::uar::persistence::client_tools::ClientToolContinuation>> { client_tools::load(self,owner,tenant,agent,batch).await }
    async fn load_client_tool_continuation_for_run(&self, owner: &str, tenant: Option<&str>, agent: &str, run: &str) -> Result<Option<crate::uar::persistence::client_tools::ClientToolContinuation>> { client_tools::load_for_run(self,owner,tenant,agent,run).await }
    async fn load_client_tool_continuation_for_session(&self, owner: &str, tenant: Option<&str>, session: &str, batch: &str) -> Result<Option<crate::uar::persistence::client_tools::ClientToolContinuation>> { client_tools::load_for_session(self,owner,tenant,session,batch).await }
    async fn compare_and_swap_client_tool_continuation(&self, before: &crate::uar::persistence::client_tools::ClientToolContinuation, after: &crate::uar::persistence::client_tools::ClientToolContinuation) -> Result<bool> { client_tools::transition(self,before,after).await }
    fn supports_durable_mcp_elicitations(&self) -> bool { true }
    async fn create_mcp_elicitation(&self, row: &crate::uar::persistence::mcp_elicitations::McpElicitationRecord) -> Result<()> { mcp_elicitations::create(self,row).await }
    async fn list_mcp_elicitations(&self, owner: &str, run: &str) -> Result<Vec<crate::uar::persistence::mcp_elicitations::McpElicitationRecord>> { mcp_elicitations::list(self,owner,run).await }
    async fn compare_and_swap_mcp_elicitation(&self, before: &crate::uar::persistence::mcp_elicitations::McpElicitationRecord, after: &crate::uar::persistence::mcp_elicitations::McpElicitationRecord) -> Result<bool> { mcp_elicitations::transition(self,before,after).await }
    fn supports_durable_agui_runs(&self) -> bool { true }
    async fn create_agui_run(&self, row: &crate::uar::persistence::agui_runs::AguiRunBinding, previous: Option<&crate::uar::persistence::agui_runs::AguiRunBinding>) -> Result<bool> { agui_runs::create(self,row,previous).await }
    async fn load_agui_run(&self, owner: &str, agent: &str, thread: &str, run: &str) -> Result<Option<crate::uar::persistence::agui_runs::AguiRunBinding>> { agui_runs::load(self,owner,agent,thread,run).await }
    async fn list_agui_runs(&self, owner: &str, agent: &str, thread: &str) -> Result<Vec<crate::uar::persistence::agui_runs::AguiRunBinding>> { agui_runs::list(self,owner,agent,thread).await }
    async fn compare_and_swap_agui_run(&self, before: &crate::uar::persistence::agui_runs::AguiRunBinding, after: &crate::uar::persistence::agui_runs::AguiRunBinding) -> Result<bool> { agui_runs::transition(self,before,after).await }
    fn supports_durable_checkpoint_resume(&self) -> bool { true }

    async fn save_resumable_checkpoint(&self, envelope: &CheckpointResumeEnvelope) -> Result<()> {
        checkpoint_records::save(self, envelope).await
    }

    async fn load_checkpoint_resume(&self, owner: &str, run: &str, checkpoint: &str)
        -> Result<Option<CheckpointResumeEnvelope>>
    {
        checkpoint_records::load(self, owner, run, checkpoint).await
    }

    async fn list_checkpoint_resumes(&self, owner: &str, run: &str) -> Result<Vec<CheckpointResumeEnvelope>> {
        checkpoint_records::list(self, owner, run).await
    }

    async fn claim_checkpoint_resume(&self, envelope: &CheckpointResumeEnvelope, claim: &CheckpointContinuationClaim)
        -> Result<CheckpointClaimOutcome>
    {
        checkpoint_records::claim(self, envelope, claim).await
    }

    async fn exclude_checkpoint_runtime_epoch(&self, epoch: &str) -> Result<()> {
        checkpoint_records::exclude_epoch(self, epoch).await
    }

    async fn register_supervisor_domain(&self, registration: &SupervisorRegistration) -> Result<()> {
        checkpoint_records::register(self, registration).await
    }

    async fn load_supervisor_domain(&self, epoch: &str) -> Result<Option<SupervisorRegistration>> {
        checkpoint_records::load_domain(self, epoch).await
    }

    async fn create_supervisor_challenge(&self, challenge: &SupervisorChallenge) -> Result<()> {
        checkpoint_records::create_challenge(self, challenge).await
    }

    async fn load_supervisor_challenge(&self, id: &str) -> Result<Option<SupervisorChallenge>> {
        checkpoint_records::load_challenge(self, id).await
    }

    async fn commit_supervisor_checkpoint_exclusion(&self, proof: &VerifiedSupervisorExclusion) -> Result<()> {
        checkpoint_records::supervisor_exclusion(self, proof).await
    }

    fn supports_durable_run_history(&self) -> bool { true }
    async fn upsert_run_history_record(&self, record: &crate::uar::persistence::run_history::RunHistoryRecord) -> Result<()> { run_history::upsert_record(self,record).await }
    async fn load_run_history_record(&self, run_id: &str) -> Result<Option<crate::uar::persistence::run_history::RunHistoryRecord>> { run_history::load_record(self,run_id).await }
    async fn append_run_history_event(&self, event: &crate::uar::persistence::run_history::RunHistoryEvent) -> Result<()> { run_history::append_event(self,event).await }
    async fn load_run_history_events(&self, run_id: &str) -> Result<Vec<crate::uar::persistence::run_history::RunHistoryEvent>> { run_history::load_events(self,run_id).await }
    async fn bind_accounting_delegation(&self, link: &accounting::AccountingDelegation) -> Result<()> { accounting_records::bind_delegation(self,link).await }
    async fn get_accounting_delegation(&self, digest: &str) -> Result<Option<accounting::AccountingCall>> { accounting_records::delegation(self,digest).await }

    async fn reconcile_a2a_cancellation(&self, owner: &str, user: &str, history_owner: &str, agent: &str, task: &str)
        -> Result<Option<crate::uar::api::a2a::durable::A2aBinding>>
    {
        a2a_bindings::reconcile_cancellation(self, owner, user, history_owner, agent, task).await
    }
    fn supports_durable_a2a_bindings(&self) -> bool { true }
    async fn create_a2a_binding(&self, record: &crate::uar::api::a2a::durable::A2aBinding) -> Result<bool> { a2a_bindings::create(self, record).await }
    async fn load_a2a_binding(&self, owner: &str, agent: &str, task: &str) -> Result<Option<crate::uar::api::a2a::durable::A2aBinding>> { a2a_bindings::load(self, owner, agent, task).await }
    async fn load_a2a_context_binding(
        &self, owner: &str, agent: &str, context: &str,
    ) -> Result<Option<crate::uar::api::a2a::durable::A2aBinding>> {
        a2a_bindings::load_context(self, owner, agent, context).await
    }
    async fn compare_and_swap_a2a_binding(&self, before: &crate::uar::api::a2a::durable::A2aBinding, after: &crate::uar::api::a2a::durable::A2aBinding) -> Result<bool> { a2a_bindings::transition(self, before, after).await }
    async fn list_a2a_bindings(&self, owner: &str, agent: &str) -> Result<Vec<crate::uar::api::a2a::durable::A2aBinding>> { a2a_bindings::list(self, owner, agent).await }

    fn supports_durable_accounting(&self) -> bool { true }
    fn durable_store_eligibility(&self) -> DurableStoreEligibility {
        DurableStoreEligibility::LocalDurable
    }
    async fn admit_remote_grant(&self, owner: &str, accounting_id: &str,
        grant: &crate::uar::api::a2a::contract::UarUsageGrant,
        activity: accounting::RemoteGrantActivity) -> Result<accounting::RemoteGrantState> {
        accounting_remote_grants::admit(self, owner, accounting_id, grant, activity).await
    }
    async fn ensure_accounting_scope(&self, id: &accounting::ScopeIdentity, limits: &accounting::ScopeLimits) -> Result<accounting::AccountingScope> { accounting_records::ensure(self,id,limits).await }
    async fn get_accounting_scope(&self, id: &accounting::ScopeIdentity) -> Result<Option<accounting::AccountingScope>> { accounting_records::scope(self,id).await }
    async fn update_accounting_scope(&self, change: &accounting::ScopeUpdate) -> Result<accounting::AccountingScope> { accounting_records::update(self,change).await }
    async fn admit_accounting_call(&self, admission: &accounting::CallAdmission) -> Result<accounting::AccountingCall> { accounting_records::admit(self,admission).await }
    async fn record_accounting_usage(&self, usage: &accounting::CallUsage) -> Result<accounting::AccountingCall> { accounting_records::usage(self,usage).await }
    async fn list_accounting_calls(&self, owner: &str, run: &str) -> Result<Vec<accounting::AccountingCall>> { accounting_records::list(self,owner,run).await }

    fn supports_durable_ingestion(&self) -> bool { true }
    async fn accept_ingestion(&self, document: &KnowledgeDocument, source: &[u8]) -> Result<IngestionJob> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&document.owner_id).await;
        ingestion_records::accept(self, document, source).await
    }
    async fn discover_ingestion(&self, limit: usize) -> Result<Vec<IngestionJob>> { ingestion_records::discover(self, limit).await }
    async fn ingestion_schedule(&self, limit: usize) -> Result<crate::uar::persistence::ingestion_records::IngestionSchedule> {
        ingestion_records::schedule(self, limit).await
    }
    async fn next_ingestion_due_at(&self) -> Result<Option<i64>> { ingestion_records::next_due_at(self).await }
    async fn get_ingestion_job(&self, owner: &str, document: &str) -> Result<Option<IngestionJob>> { ingestion_records::get(self, owner, document).await }
    async fn get_ingestion_source(&self, job: &IngestionJob) -> Result<Option<Vec<u8>>> { ingestion_records::source(self, job).await }
    async fn transition_ingestion(&self, before: &IngestionJob, after: &IngestionJob) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&before.owner_id).await;
        ingestion_records::transition(self, before, after).await
    }
    async fn publish_ingestion(&self, job: &IngestionJob, publication: &IngestionPublication) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&job.owner_id).await;
        ingestion_records::publish(self, job, publication).await
    }
    async fn reconcile_ingestion(&self) -> Result<()> { ingestion_records::reconcile(self).await }
    async fn begin_knowledge_regeneration(&self, owner: &str, kb: &str,
        target: &crate::uar::domain::knowledge::EmbeddingFingerprint)
        -> Result<crate::uar::domain::knowledge::KnowledgeRegeneration> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner).await;
        ingestion_records::begin_regeneration(self, owner, kb, target).await
    }
    async fn search_knowledge_scoped_in_space(&self, owner: &str, ids: &[&str], query: &[f32],
        limit: usize, min_score: f32, space: &crate::uar::domain::knowledge::EmbeddingFingerprint)
        -> Result<Vec<KnowledgeMatch>> {
        ingestion_records::search_in_space(self, owner, Some(ids), query, limit, min_score, Some(space)).await
    }

    fn supports_durable_approvals(&self) -> bool { true }
    async fn create_approval_record(&self, record: &ApprovalRecord) -> Result<()> { approval_records::create(self, record).await }
    async fn transition_approval_record(&self, before: &ApprovalRecord, after: &ApprovalRecord) -> Result<bool> { approval_records::transition(self, before, after).await }
    async fn approval_issuer_excluded(&self, record: &ApprovalRecord) -> Result<bool> {
        approval_records::issuer_excluded(self, record).await
    }
    async fn list_approval_records(&self, owner: &str, run: &str) -> Result<Vec<ApprovalRecord>> { approval_records::list(self, owner, run).await }

    async fn create_presentation(
        &self,
        owner_id: &str,
        draft: &PresentationDraft,
    ) -> Result<Presentation> {
        let record = presentations::new_record(owner_id, draft)?;
        sqlx::query("INSERT INTO presentations (owner_id, presentation_id, revision, data) VALUES ($1, $2, $3, $4)")
            .bind(owner_id).bind(&record.id).bind(record.revision as i64)
            .bind(serde_json::to_value(&record)?).execute(&self.pool).await?;
        Ok(record)
    }

    async fn get_presentation(&self, owner_id: &str, id: &str) -> Result<Option<Presentation>> {
        let row = sqlx::query(
            "SELECT data FROM presentations WHERE owner_id = $1 AND presentation_id = $2",
        )
        .bind(owner_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| Ok(serde_json::from_value(row.try_get("data")?)?))
            .transpose()
    }

    async fn list_presentations(&self, owner_id: &str) -> Result<Vec<Presentation>> {
        let rows = sqlx::query(
            "SELECT data FROM presentations WHERE owner_id = $1 ORDER BY presentation_id",
        )
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| Ok(serde_json::from_value(row.try_get("data")?)?))
            .collect()
    }

    async fn update_presentation(
        &self,
        owner_id: &str,
        id: &str,
        expected_revision: u64,
        draft: &PresentationDraft,
    ) -> Result<Presentation> {
        let current = self
            .get_presentation(owner_id, id)
            .await?
            .ok_or(PresentationStoreError::NotFound)?;
        let next = presentations::next_record(&current, expected_revision, draft)?;
        let result = sqlx::query("UPDATE presentations SET revision = $1, data = $2 WHERE owner_id = $3 AND presentation_id = $4 AND revision = $5")
            .bind(next.revision as i64).bind(serde_json::to_value(&next)?).bind(owner_id).bind(id)
            .bind(current.revision as i64).execute(&self.pool).await?;
        if result.rows_affected() != 1 {
            return Err(PresentationStoreError::Conflict.into());
        }
        Ok(next)
    }

    async fn delete_presentation(
        &self,
        owner_id: &str,
        id: &str,
        expected_revision: u64,
    ) -> Result<()> {
        let current = self
            .get_presentation(owner_id, id)
            .await?
            .ok_or(PresentationStoreError::NotFound)?;
        if current.revision != expected_revision {
            return Err(PresentationStoreError::Conflict.into());
        }
        let result = sqlx::query("DELETE FROM presentations WHERE owner_id = $1 AND presentation_id = $2 AND revision = $3")
            .bind(owner_id).bind(id).bind(current.revision as i64).execute(&self.pool).await?;
        if result.rows_affected() != 1 {
            return Err(PresentationStoreError::Conflict.into());
        }
        Ok(())
    }

    async fn create_agent_root(
        &self,
        owner_id: &str,
        thread: &AgentThread,
    ) -> Result<PersistedAgentThread> {
        let record = agent_threads::new_root(owner_id, thread)?;
        let mut transaction = self.pool.begin().await?;
        insert_agent_thread(&mut transaction, &record).await?;
        transaction.commit().await?;
        Ok(record)
    }

    async fn create_agent_child(
        &self,
        owner_id: &str,
        thread: &AgentThread,
        edge: &AgentEdge,
    ) -> Result<PersistedAgentThread> {
        let parent_id = thread
            .parent_thread_id
            .as_deref()
            .ok_or(AgentThreadStoreError::InvalidTransition)?;
        let mut transaction = self.pool.begin().await?;
        // Root-first shared locks allow concurrent siblings but serialize the
        // spawn against root/parent status updates, including cancellation.
        let root_row = sqlx::query(
            "SELECT data FROM agent_threads WHERE owner_id = $1 AND thread_id = $2 FOR SHARE",
        )
        .bind(owner_id)
        .bind(&thread.root_thread_id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(AgentThreadStoreError::NotFound)?;
        let root: PersistedAgentThread = serde_json::from_value(root_row.try_get("data")?)?;
        agent_threads::validate_lookup(&root, owner_id, &thread.root_thread_id)?;
        let parent = if parent_id == thread.root_thread_id {
            root.clone()
        } else {
            let parent_row = sqlx::query(
                "SELECT data FROM agent_threads WHERE owner_id = $1 AND thread_id = $2 FOR SHARE",
            )
            .bind(owner_id)
            .bind(parent_id)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(AgentThreadStoreError::NotFound)?;
            let parent: PersistedAgentThread = serde_json::from_value(parent_row.try_get("data")?)?;
            agent_threads::validate_lookup(&parent, owner_id, parent_id)?;
            parent
        };
        let record = agent_threads::new_child(owner_id, thread, edge, &parent, &root)?;
        insert_agent_thread(&mut transaction, &record).await?;
        let inserted = sqlx::query(
            "INSERT INTO agent_edges (owner_id, child_thread_id, parent_thread_id, root_thread_id, root_run_id, canonical_path, data)
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
        ).bind(owner_id).bind(&edge.child_thread_id).bind(&edge.parent_thread_id)
            .bind(&edge.root_thread_id).bind(&edge.root_run_id).bind(&edge.canonical_path)
            .bind(serde_json::to_value(edge)?).execute(&mut *transaction).await?;
        if inserted.rows_affected() != 1 {
            return Err(AgentThreadStoreError::AlreadyExists.into());
        }
        transaction.commit().await?;
        Ok(record)
    }

    async fn load_agent_thread(
        &self,
        owner_id: &str,
        thread_id: &str,
    ) -> Result<Option<PersistedAgentThread>> {
        let row =
            sqlx::query("SELECT data FROM agent_threads WHERE owner_id = $1 AND thread_id = $2")
                .bind(owner_id)
                .bind(thread_id)
                .fetch_optional(&self.pool)
                .await?;
        row.map(|row| {
            let record: PersistedAgentThread = serde_json::from_value(row.try_get("data")?)?;
            agent_threads::validate_lookup(&record, owner_id, thread_id)?;
            Ok(record)
        })
        .transpose()
    }

    async fn update_agent_thread(
        &self,
        owner_id: &str,
        expected_revision: u64,
        thread: &AgentThread,
    ) -> Result<PersistedAgentThread> {
        let current = self
            .load_agent_thread(owner_id, &thread.thread_id)
            .await?
            .ok_or(AgentThreadStoreError::NotFound)?;
        let next = agent_threads::next_record(owner_id, &current, expected_revision, thread)?;
        let updated = sqlx::query(
            "UPDATE agent_threads SET revision = $1, data = $2
             WHERE owner_id = $3 AND thread_id = $4 AND revision = $5",
        )
        .bind(next.revision as i64)
        .bind(serde_json::to_value(&next)?)
        .bind(owner_id)
        .bind(&thread.thread_id)
        .bind(expected_revision as i64)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(AgentThreadStoreError::Conflict.into());
        }
        Ok(next)
    }

    async fn list_agent_threads(
        &self,
        owner_id: &str,
        root_run_id: &str,
    ) -> Result<Vec<PersistedAgentThread>> {
        let rows =
            sqlx::query("SELECT data FROM agent_threads WHERE owner_id = $1 AND root_run_id = $2")
                .bind(owner_id)
                .bind(root_run_id)
                .fetch_all(&self.pool)
                .await?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            records.push(serde_json::from_value(row.try_get("data")?)?);
        }
        Ok(agent_threads::ordered_threads(
            records,
            owner_id,
            root_run_id,
        )?)
    }

    async fn list_agent_edges(&self, owner_id: &str, root_run_id: &str) -> Result<Vec<AgentEdge>> {
        let rows =
            sqlx::query("SELECT data FROM agent_edges WHERE owner_id = $1 AND root_run_id = $2")
                .bind(owner_id)
                .bind(root_run_id)
                .fetch_all(&self.pool)
                .await?;
        let mut edges = Vec::with_capacity(rows.len());
        for row in rows {
            edges.push(serde_json::from_value(row.try_get("data")?)?);
        }
        // Read edges first: lineage is immutable and cannot be deleted through
        // this API, so a concurrent spawn cannot make an already-read edge orphaned.
        let threads = self.list_agent_threads(owner_id, root_run_id).await?;
        Ok(agent_threads::ordered_edges(
            edges,
            &threads,
            owner_id,
            root_run_id,
        )?)
    }

    async fn save_canonical_tool_receipt(
        &self,
        receipt: &CanonicalToolReceipt,
    ) -> Result<CanonicalToolReceipt> {
        receipt.validate()?;
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO canonical_tool_receipt_runs (owner_id, run_id, retained_bytes)
             VALUES ($1, $2, 0) ON CONFLICT DO NOTHING",
        )
        .bind(&receipt.owner_id)
        .bind(&receipt.run_id)
        .execute(&mut *transaction)
        .await?;
        let retained_before: i64 = sqlx::query(
            "SELECT retained_bytes FROM canonical_tool_receipt_runs
             WHERE owner_id = $1 AND run_id = $2 FOR UPDATE",
        )
        .bind(&receipt.owner_id)
        .bind(&receipt.run_id)
        .fetch_one(&mut *transaction)
        .await?
        .try_get("retained_bytes")?;
        let existing = sqlx::query(
            "SELECT data FROM canonical_tool_receipts
             WHERE owner_id = $1 AND run_id = $2 AND call_id = $3",
        )
        .bind(&receipt.owner_id)
        .bind(&receipt.run_id)
        .bind(&receipt.call_id)
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some(row) = existing {
            let stored: CanonicalToolReceipt = serde_json::from_value(row.try_get("data")?)?;
            let stored = agent_threads::reconcile_canonical_receipt(&stored, receipt)?;
            transaction.commit().await?;
            return Ok(stored);
        }
        let retained_before = u64::try_from(retained_before)
            .map_err(|_| CanonicalReceiptStoreError::InvalidRecord)?;
        let stored = receipt.clone().admit_to_run(retained_before)?;
        let inserted = sqlx::query(
            "INSERT INTO canonical_tool_receipts
             (owner_id, run_id, call_id, sequence, retained_bytes, data)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
        )
        .bind(&stored.owner_id)
        .bind(&stored.run_id)
        .bind(&stored.call_id)
        .bind(stored.sequence as i64)
        .bind(stored.retained_bytes as i64)
        .bind(serde_json::to_value(&stored)?)
        .execute(&mut *transaction)
        .await?;
        if inserted.rows_affected() != 1 {
            return Err(CanonicalReceiptStoreError::Conflict.into());
        }
        sqlx::query(
            "UPDATE canonical_tool_receipt_runs SET retained_bytes = retained_bytes + $1
             WHERE owner_id = $2 AND run_id = $3",
        )
        .bind(stored.retained_bytes as i64)
        .bind(&stored.owner_id)
        .bind(&stored.run_id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn list_canonical_tool_receipts(
        &self,
        owner_id: &str,
        run_id: &str,
    ) -> Result<Vec<CanonicalToolReceipt>> {
        let rows = sqlx::query(
            "SELECT data FROM canonical_tool_receipts WHERE owner_id = $1 AND run_id = $2",
        )
        .bind(owner_id)
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        let mut receipts = Vec::with_capacity(rows.len());
        for row in rows {
            receipts.push(serde_json::from_value(row.try_get("data")?)?);
        }
        Ok(agent_threads::ordered_canonical_receipts(
            receipts, owner_id, run_id,
        )?)
    }

    async fn save_tool_admission_evidence(
        &self,
        evidence: &ToolAdmissionEvidence,
    ) -> Result<ToolAdmissionEvidence> {
        evidence.validate()?;
        let mut tx = self.pool.begin().await?;
        if !evidence.state.is_terminal() {
            checkpoint_records::require_active_epoch(&mut tx, &evidence.runtime_epoch).await?;
        }
        let inserted = sqlx::query(
            "INSERT INTO tool_admission_evidence
             (owner_id, invocation_id, state, root_run_id, run_id, occurred_at, data)
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
        )
        .bind(&evidence.owner_id)
        .bind(&evidence.invocation_id)
        .bind(format!("{:?}", evidence.state))
        .bind(&evidence.root_run_id)
        .bind(&evidence.run_id)
        .bind(evidence.occurred_at)
        .bind(serde_json::to_value(evidence)?)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 1 {
            tx.commit().await?;
            return Ok(evidence.clone());
        }
        let row = sqlx::query(
            "SELECT data FROM tool_admission_evidence
             WHERE owner_id = $1 AND invocation_id = $2 AND state = $3",
        )
        .bind(&evidence.owner_id)
        .bind(&evidence.invocation_id)
        .bind(format!("{:?}", evidence.state))
        .fetch_one(&mut *tx)
        .await?;
        let stored: ToolAdmissionEvidence = serde_json::from_value(row.try_get("data")?)?;
        anyhow::ensure!(stored == *evidence, "Conflicting tool admission evidence");
        tx.commit().await?;
        Ok(stored)
    }

    async fn list_tool_admission_evidence(
        &self,
        owner_id: &str,
    ) -> Result<Vec<ToolAdmissionEvidence>> {
        let rows = sqlx::query(
            "SELECT data FROM tool_admission_evidence
             WHERE owner_id = $1 ORDER BY occurred_at, invocation_id, state",
        )
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| Ok(serde_json::from_value(row.try_get("data")?)?))
            .collect()
    }

    fn subscribe_persisted_session_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.session_changes.subscribe())
    }

    async fn next_persisted_session_expiry(
        &self,
        idle_timeout: chrono::Duration,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        let seconds = idle_timeout.num_seconds();
        if seconds < 0 { return Ok(None); }
        let row = sqlx::query(
            "SELECT MIN(_uar_try_timestamptz(data->>'last_activity') + ($1 * INTERVAL '1 second')) AS deadline              FROM sessions              WHERE _uar_try_timestamptz(data->>'last_activity') + ($1 * INTERVAL '1 second') > NOW()",
        )
        .bind(seconds)
        .fetch_one(&self.pool)
        .await?;
        row.try_get("deadline").map_err(anyhow::Error::from)
    }

    async fn save_session(&self, session: &Session) -> Result<()> {
        let id = crate::uar::persistence::session_storage_key(session.owner_id(), session.id());
        let next = session.to_state();
        let data = serde_json::to_value(&next)?;
        if next.is_history_protected() {
            let mut tx = self.pool.begin().await?;
            let row = sqlx::query("SELECT data FROM sessions WHERE id = $1 FOR UPDATE")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow::anyhow!("protected history base missing"))?;
            let committed = serde_json::from_value(row.try_get("data")?)?;
            next.validate_save_over(Some(&committed))?;
            let result = sqlx::query("UPDATE sessions SET data = $2, updated_at = NOW() WHERE id = $1")
                .bind(&id)
                .bind(data)
                .execute(&mut *tx)
                .await?;
            anyhow::ensure!(result.rows_affected() == 1, "protected history save conflict");
            tx.commit().await?;
        } else {
            let result = sqlx::query(
                "INSERT INTO sessions (id, data, created_at, updated_at)
                 VALUES ($1, $2, NOW(), NOW())
                 ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data, updated_at = NOW()
                 WHERE sessions.data->>'protected_history' IS NULL",
            )
            .bind(&id)
            .bind(data)
            .execute(&self.pool)
            .await?;
            anyhow::ensure!(result.rows_affected() == 1, "protected history save conflict");
        }

        self.session_changes.send_modify(|generation| {
            *generation = generation.saturating_add(1);
        });
        Ok(())
    }

    async fn load_session(&self, owner_id: &str, id: &str) -> Result<Option<Session>> {
        let storage_id = crate::uar::persistence::session_storage_key(owner_id, id);
        let row = sqlx::query("SELECT data FROM sessions WHERE id = $1")
            .bind(&storage_id)
            .fetch_optional(&self.pool)
            .await?;

        if let Some(row) = row {
            let val: serde_json::Value = row.try_get("data")?;
            let session: Session = serde_json::from_value(val)?;
            anyhow::ensure!(session.owner_id() == owner_id && session.id() == id, "Session partition mismatch");
            Ok(Some(session))
        } else {
            self.adopt_legacy_session(owner_id, id).await
        }
    }

    async fn list_sessions(&self, owner_id: &str) -> Result<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT data FROM sessions WHERE data->>'owner_id' = $1 ORDER BY data->>'id', id",
        )
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;

        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            let value: serde_json::Value = row.try_get("data")?;
            let session: Session = serde_json::from_value(value)?;
            anyhow::ensure!(session.owner_id() == owner_id, "Session partition mismatch");
            sessions.push(session);
        }
        Ok(sessions)
    }

    async fn delete_session(&self, owner_id: &str, id: &str) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        if self.load_session(owner_id, id).await?.is_none() { return Ok(false); }
        let storage_id = crate::uar::persistence::session_storage_key(owner_id, id);
        let mut tx = self.pool.begin().await?;

        // Delete the session itself
        let result = sqlx::query("DELETE FROM sessions WHERE id = $1")
            .bind(&storage_id)
            .execute(&mut *tx)
            .await?;
        let existed = result.rows_affected() > 0;

        // Cascade: conversation policy (conversation_id often matches session_id)
        let policy_delete = if owner_id == crate::session::ANONYMOUS_SESSION_OWNER {
            "DELETE FROM conversation_policies WHERE owner_id = $1 AND conversation_id = $2"
        } else {
            "DELETE FROM principal_conversation_policies WHERE owner_id = $1 AND conversation_id = $2"
        };
        sqlx::query(policy_delete)
            .bind(owner_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;

        // Cost/accounting and admission evidence remain host lifecycle-owned;
        // a session ID does not carry authority over those independent records.
        tx.commit().await?;
        if existed {
            self.session_changes.send_modify(|generation| {
                *generation = generation.saturating_add(1);
            });
        }
        Ok(existed)
    }

    async fn list_expired_sessions(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(String, String)>> {
        // Expiry is decided in SQL from the stored `last_activity`. Rows whose
        // timestamp is unreadable are returned flagged so they are counted, not
        // silently dropped and not allowed to fail the scan.
        let rows = sqlx::query(
            r"
            SELECT id, data, (last_activity IS NULL) AS malformed
            FROM (
                SELECT id, data, _uar_try_timestamptz(data->>'last_activity') AS last_activity
                FROM sessions
            ) AS scanned
            WHERE last_activity IS NULL OR last_activity < $1
            ORDER BY id
            ",
        )
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await?;

        let mut expired = Vec::with_capacity(rows.len());
        let mut malformed = 0_usize;
        for row in rows {
            let storage_id: String = row.try_get("id")?;
            let unreadable_timestamp: bool = row.try_get("malformed")?;
            let data: serde_json::Value = row.try_get("data")?;
            let session_id = data.get("id").and_then(serde_json::Value::as_str);
            let owner_id = data
                .get("owner_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(crate::session::ANONYMOUS_SESSION_OWNER);
            match session_id {
                Some(session_id)
                    if !unreadable_timestamp
                        && session_storage_id_matches(&storage_id, owner_id, session_id) =>
                {
                    expired.push((owner_id.to_string(), session_id.to_string()));
                }
                _ => malformed += 1,
            }
        }
        if malformed > 0 {
            tracing::warn!(
                malformed,
                "skipped persisted sessions with an unreadable last_activity or a storage key that does not match the stored owner and id"
            );
        }
        Ok(expired)
    }

    async fn save_conversation_policy(&self, record: &ConversationPolicyRecord) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&record.owner_id).await;
        sqlx::query(
            r"
            INSERT INTO conversation_policies (owner_id, conversation_id, policy, updated_at)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (owner_id, conversation_id) DO UPDATE SET
                policy = EXCLUDED.policy,
                updated_at = EXCLUDED.updated_at
            ",
        )
        .bind(&record.owner_id)
        .bind(&record.conversation_id)
        .bind(serde_json::to_value(&record.policy)?)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Option<ConversationPolicyRecord>> {
        let row = sqlx::query(
            "SELECT owner_id, conversation_id, policy, updated_at FROM conversation_policies WHERE owner_id = $1 AND conversation_id = $2",
        )
        .bind(owner_id)
        .bind(conversation_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            Ok(ConversationPolicyRecord {
                owner_id: row.try_get("owner_id")?,
                conversation_id: row.try_get("conversation_id")?,
                policy: serde_json::from_value(row.try_get("policy")?)?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .transpose()
    }

    async fn delete_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        sqlx::query(
            "DELETE FROM conversation_policies WHERE owner_id = $1 AND conversation_id = $2",
        )
        .bind(owner_id)
        .bind(conversation_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn save_principal_conversation_policy(
        &self,
        record: &ConversationPolicyRecord,
        expected: Option<&crate::uar::domain::policy::RunPolicy>,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&record.owner_id).await;
        let result = if let Some(expected) = expected {
            sqlx::query("UPDATE principal_conversation_policies SET policy = $3, updated_at = $4 WHERE owner_id = $1 AND conversation_id = $2 AND policy = $5")
                .bind(&record.owner_id).bind(&record.conversation_id)
                .bind(serde_json::to_value(&record.policy)?).bind(record.updated_at)
                .bind(serde_json::to_value(expected)?).execute(&self.pool).await?
        } else {
            sqlx::query("INSERT INTO principal_conversation_policies (owner_id, conversation_id, policy, updated_at) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING")
                .bind(&record.owner_id).bind(&record.conversation_id)
                .bind(serde_json::to_value(&record.policy)?).bind(record.updated_at)
                .execute(&self.pool).await?
        };
        Ok(result.rows_affected() == 1)
    }

    async fn load_principal_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Option<ConversationPolicyRecord>> {
        let row = sqlx::query(
            "SELECT owner_id, conversation_id, policy, updated_at FROM principal_conversation_policies WHERE owner_id = $1 AND conversation_id = $2",
        )
        .bind(owner_id)
        .bind(conversation_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            Ok(ConversationPolicyRecord {
                owner_id: row.try_get("owner_id")?,
                conversation_id: row.try_get("conversation_id")?,
                policy: serde_json::from_value(row.try_get("policy")?)?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .transpose()
    }

    async fn save_user_prompt_caching_settings(
        &self,
        settings: &UserPromptCachingSettings,
    ) -> Result<()> {
        sqlx::query(
            r"
            INSERT INTO user_prompt_caching_settings
                (principal_id, prompt_caching_enabled, preferred_scope, updated_at)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (principal_id) DO UPDATE SET
                prompt_caching_enabled = EXCLUDED.prompt_caching_enabled,
                preferred_scope = EXCLUDED.preferred_scope,
                updated_at = EXCLUDED.updated_at
            ",
        )
        .bind(&settings.user_id)
        .bind(settings.prompt_caching_enabled)
        .bind(serde_json::to_value(settings.preferred_scope)?)
        .bind(settings.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_user_prompt_caching_settings(
        &self,
        principal_id: &str,
    ) -> Result<Option<UserPromptCachingSettings>> {
        let row = sqlx::query(
            "SELECT prompt_caching_enabled, preferred_scope, updated_at \
             FROM user_prompt_caching_settings WHERE principal_id = $1",
        )
        .bind(principal_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| {
            Ok(UserPromptCachingSettings {
                user_id: principal_id.to_owned(),
                prompt_caching_enabled: row.try_get("prompt_caching_enabled")?,
                preferred_scope: serde_json::from_value(row.try_get("preferred_scope")?)?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .transpose()
    }

    async fn save_skill(&self, skill: &Skill, embedding: &[f32]) -> Result<()> {
        // The embedding's space is unknown here, so none is recorded: the row is
        // excluded from space-fenced search until it is re-embedded in a known space.
        self.write_skill(skill, embedding, None).await
    }

    async fn save_skill_in_space(
        &self,
        skill: &Skill,
        embedding: &[f32],
        space: &crate::uar::domain::knowledge::EmbeddingFingerprint,
    ) -> Result<()> {
        self.write_skill(skill, embedding, Some(space)).await
    }

    async fn create_skill_if_absent(&self, skill: &Skill, embedding: &[f32]) -> Result<bool> {
        self.insert_skill_if_absent(skill, embedding, None).await
    }

    async fn create_skill_if_absent_in_space(
        &self,
        skill: &Skill,
        embedding: &[f32],
        space: &crate::uar::domain::knowledge::EmbeddingFingerprint,
    ) -> Result<bool> {
        self.insert_skill_if_absent(skill, embedding, Some(space)).await
    }

    async fn update_skill_selection(
        &self,
        skill_id: &str,
        enabled: bool,
        scoped_config: &[crate::uar::domain::skills::ScopedSkillConfig],
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE skills SET definition = jsonb_set(
             jsonb_set(definition, '{enabled}', $2::jsonb, true),
             '{scoped_config}', $3::jsonb, true) WHERE skill_id = $1",
        )
        .bind(skill_id)
        .bind(serde_json::json!(enabled))
        .bind(serde_json::to_value(scoped_config)?)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn search_skills(&self, query_vec: &[f32], limit: usize) -> Result<Vec<SkillMatch>> {
        self.search_skills_fenced(query_vec, limit, None).await
    }

    async fn search_skills_in_space(
        &self,
        query_vec: &[f32],
        limit: usize,
        space: &crate::uar::domain::knowledge::EmbeddingFingerprint,
    ) -> Result<Vec<SkillMatch>> {
        self.search_skills_fenced(query_vec, limit, Some(space)).await
    }

    async fn skill_ids_outside_space(
        &self,
        space: &crate::uar::domain::knowledge::EmbeddingFingerprint,
    ) -> Result<Vec<String>> {
        let rows = sqlx::query(
            r"
            SELECT skill_id FROM skills
            WHERE embedding IS NOT NULL
              AND embedding_fingerprint IS DISTINCT FROM $1
            ORDER BY skill_id
            ",
        )
        .bind(serde_json::to_value(space)?)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| row.try_get("skill_id").map_err(anyhow::Error::from))
            .collect()
    }

    async fn set_skill_embedding(
        &self,
        skill_id: &str,
        embedding: &[f32],
        space: &crate::uar::domain::knowledge::EmbeddingFingerprint,
    ) -> Result<bool> {
        let (embedding_vector, fingerprint) = skill_embedding_columns(embedding, Some(space))?;
        let result = sqlx::query(
            r"
            UPDATE skills
            SET embedding = $2, embedding_fingerprint = $3, updated_at = NOW()
            WHERE skill_id = $1
            ",
        )
        .bind(skill_id)
        .bind(embedding_vector)
        .bind(fingerprint)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn load_skill(&self, id: &str) -> Result<Option<Skill>> {
        let definition: Option<serde_json::Value> = sqlx::query_scalar("SELECT definition FROM skills WHERE skill_id=$1")
            .bind(id).fetch_optional(&self.pool).await?;
        let skill: Option<Skill> = definition.map(serde_json::from_value).transpose()?;
        anyhow::ensure!(skill.as_ref().is_none_or(|row| row.skill_id == id), "skill_storage_identity_conflict");
        Ok(skill)
    }

    async fn list_skills(&self) -> Result<Vec<Skill>> {
        let rows = sqlx::query("SELECT definition FROM skills ORDER BY created_at")
            .fetch_all(&self.pool)
            .await?;

        let mut skills = Vec::new();
        for row in rows {
            let val: serde_json::Value = row.try_get("definition")?;
            let skill: Skill = serde_json::from_value(val)?;
            skills.push(skill);
        }
        Ok(skills)
    }

    async fn delete_skill(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM skills WHERE skill_id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn save_knowledge_base(&self, kb: &KnowledgeBase) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&kb.owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(&kb.owner_id)?;
        let config = serde_json::to_value(&kb.config)?;

        let changed = sqlx::query(namespace.sql(r"
            INSERT INTO knowledge_bases (id, owner_id, name, description, config, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
            ON CONFLICT (owner_id, id) DO UPDATE SET
                name = EXCLUDED.name,
                description = EXCLUDED.description,
                config = (EXCLUDED.config - 'indexed_embedding') || jsonb_build_object('indexed_embedding',
                    COALESCE(NULLIF(knowledge_bases.config->'indexed_embedding','null'::jsonb), EXCLUDED.config->'indexed_embedding')),
                updated_at = NOW()
            WHERE COALESCE(knowledge_bases.config->'regeneration'->>'state','complete')='complete'
                AND COALESCE(knowledge_bases.config->'regeneration','null'::jsonb)=COALESCE(EXCLUDED.config->'regeneration','null'::jsonb)
            "))
        .bind(&kb.id)
        .bind(&kb.owner_id)
        .bind(&kb.name)
        .bind(&kb.description)
        .bind(config)
        .execute(&self.pool)
        .await?;
        anyhow::ensure!(changed.rows_affected() == 1, crate::uar::rag::regeneration::RegenerationError::Conflict);
        Ok(())
    }

    async fn get_knowledge_chunk(&self, owner_id: &str, id: uuid::Uuid) -> Result<Option<KnowledgeChunk>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let row = sqlx::query(namespace.sql("SELECT id, owner_id, kb_id, document_id, content, metadata, created_at
            FROM knowledge_chunks WHERE owner_id = $1 AND id = $2"))
            .bind(owner_id).bind(id).fetch_optional(&self.pool).await?;
        row.map(|row| {
            let created: Option<chrono::DateTime<chrono::Utc>> = row.try_get("created_at")?;
            Ok(KnowledgeChunk {
                id: row.try_get("id")?, owner_id: row.try_get("owner_id")?, kb_id: row.try_get("kb_id")?,
                document_id: row.try_get("document_id")?, content: row.try_get("content")?,
                metadata: row.try_get("metadata")?, embedding: Vec::new(),
                created_at: created.map(|at| at.to_rfc3339()).unwrap_or_default(),
            })
        }).transpose()
    }

    async fn score_knowledge_chunk(&self, owner_id: &str, id: uuid::Uuid, query: &[f32]) -> Result<Option<KnowledgeMatch>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let row = sqlx::query(namespace.sql("SELECT id, owner_id, kb_id, document_id, content, metadata, created_at,
            1 - (embedding <=> $3::vector) AS score FROM knowledge_chunks
            WHERE owner_id = $1 AND id = $2 AND vector_dims(embedding) = vector_dims($3::vector)"))
            .bind(owner_id).bind(id).bind(Vector::from(query.to_vec())).fetch_optional(&self.pool).await?;
        row.map(|row| {
            let created: Option<chrono::DateTime<chrono::Utc>> = row.try_get("created_at")?;
            Ok(KnowledgeMatch { score: row.try_get::<f64, _>("score")? as f32, chunk: KnowledgeChunk {
                id: row.try_get("id")?, owner_id: row.try_get("owner_id")?, kb_id: row.try_get("kb_id")?,
                document_id: row.try_get("document_id")?, content: row.try_get("content")?, metadata: row.try_get("metadata")?,
                embedding: Vec::new(), created_at: created.map(|at| at.to_rfc3339()).unwrap_or_default(),
            }})
        }).transpose()
    }

    async fn save_chunk(&self, chunk: &KnowledgeChunk) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&chunk.owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(&chunk.owner_id)?;
        let mut tx = self.pool.begin().await?;
        let config = ingestion_records::lock_writable_kb(&mut tx, namespace, &chunk.owner_id, &chunk.kb_id).await?;
        if let Some(indexed) = &config.indexed_embedding {
            anyhow::ensure!(indexed.dimension == chunk.embedding.len(), "chunk embedding dimension differs from indexed knowledge space");
            if let Some(space) = chunk.metadata.as_ref().and_then(|metadata| metadata.get("embedding_space")) {
                anyhow::ensure!(*space == serde_json::to_value(indexed)?, "chunk embedding space was superseded");
            }
        }
        let embedding_vector = Vector::from(chunk.embedding.clone());
        let metadata = serde_json::to_value(&chunk.metadata)?;

        sqlx::query(namespace.sql(r"
            INSERT INTO knowledge_chunks (id, owner_id, kb_id, document_id, content, metadata, embedding, created_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, NOW())
            ON CONFLICT (owner_id, id) DO UPDATE SET
                kb_id = EXCLUDED.kb_id,
                document_id = EXCLUDED.document_id,
                content = EXCLUDED.content,
                metadata = EXCLUDED.metadata,
                embedding = EXCLUDED.embedding
            "))
        .bind(chunk.id)
        .bind(&chunk.owner_id)
        .bind(&chunk.kb_id)
        .bind(&chunk.document_id)
        .bind(&chunk.content)
        .bind(metadata)
        .bind(embedding_vector)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn search_knowledge(
        &self,
        owner_id: &str,
        query_vec: &[f32],
        limit: usize,
        min_score: f32,
    ) -> Result<Vec<KnowledgeMatch>> {
        ingestion_records::search_in_space(self, owner_id, None, query_vec, limit, min_score, None).await
    }

    // Agent Persistence
    async fn save_agent(&self, agent: &crate::uar::domain::artifact::AgentArtifact) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        let definition = serde_json::to_value(agent)?;

        sqlx::query(
            r"
            INSERT INTO agents (id, name, version, definition, created_at, updated_at)
            VALUES ($1, $2, $3, $4, NOW(), NOW())
            ON CONFLICT (id) DO UPDATE SET
                name = EXCLUDED.name,
                version = EXCLUDED.version,
                definition = EXCLUDED.definition,
                updated_at = NOW()
            ",
        )
        .bind(&agent.id)
        .bind(&agent.metadata.title) // Use title as name? Or name field? Artifact has no top-level name?
        // Wait, AgentArtifact has `metadata.title`. It doesn't have top-level `name`.
        // The JSON in test showed "name" inside metadata? No.
        // Let's check AgentArtifact struct.
        // Assuming metadata.title is the name for now.
        .bind(&agent.version)
        .bind(definition)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_agent(
        &self,
        id: &str,
    ) -> Result<Option<crate::uar::domain::artifact::AgentArtifact>> {
        let row = sqlx::query("SELECT definition FROM agents WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;

        if let Some(row) = row {
            let val: serde_json::Value = row.try_get("definition")?;
            let agent: crate::uar::domain::artifact::AgentArtifact = serde_json::from_value(val)?;
            Ok(Some(agent))
        } else {
            Ok(None)
        }
    }

    async fn save_agent_if_unchanged(
        &self,
        expected: &crate::uar::domain::artifact::AgentArtifact,
        updated: &crate::uar::domain::artifact::AgentArtifact,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        anyhow::ensure!(expected.id == updated.id, "Agent update identity mismatch");
        let row = sqlx::query("SELECT definition FROM agents WHERE id = $1")
            .bind(&expected.id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let baseline: serde_json::Value = row.try_get("definition")?;
        // Compare the decoded contract, but condition the write on raw stored
        // JSON so legacy records with omitted default fields remain editable.
        let current: crate::uar::domain::artifact::AgentArtifact =
            serde_json::from_value(baseline.clone())?;
        if serde_json::to_value(current)? != serde_json::to_value(expected)? {
            return Ok(false);
        }
        let result = sqlx::query("UPDATE agents SET name = $2, version = $3, definition = $4, updated_at = now() WHERE id = $1 AND definition = $5")
            .bind(&updated.id).bind(&updated.metadata.title).bind(&updated.version)
            .bind(serde_json::to_value(updated)?).bind(baseline).execute(&self.pool).await?;
        Ok(result.rows_affected() == 1)
    }

    async fn load_agent_by_name(
        &self,
        name: &str,
    ) -> Result<Option<crate::uar::domain::artifact::AgentArtifact>> {
        let row = sqlx::query("SELECT definition FROM agents WHERE name = $1")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;

        if let Some(row) = row {
            let val: serde_json::Value = row.try_get("definition")?;
            let agent: crate::uar::domain::artifact::AgentArtifact = serde_json::from_value(val)?;
            Ok(Some(agent))
        } else {
            Ok(None)
        }
    }

    async fn list_agents(&self) -> Result<Vec<crate::uar::domain::artifact::AgentArtifact>> {
        let rows = sqlx::query("SELECT definition FROM agents")
            .fetch_all(&self.pool)
            .await?;

        let mut agents = Vec::new();
        for row in rows {
            let val: serde_json::Value = row.try_get("definition")?;
            let agent: crate::uar::domain::artifact::AgentArtifact = serde_json::from_value(val)?;
            agents.push(agent);
        }
        Ok(agents)
    }

    async fn delete_agent(&self, id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        sqlx::query("DELETE FROM agents WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // A host using PersistenceLayer alone has not attached MemoryService. Memory
    // lives in the vendored Surreal memory backend, so Postgres refuses instead
    // of acknowledging a lost write or an empty search (same contract as the
    // SurrealDB provider).
    async fn save_memory(&self, _memory: &crate::uar::domain::memory::Memory) -> Result<()> {
        anyhow::bail!("memory_service_required: attach the runtime MemoryService before saving memory")
    }

    async fn search_memory(
        &self,
        _agent_id: Option<&str>,
        _query_vec: &[f32],
        _limit: usize,
        _min_score: f32,
    ) -> Result<Vec<crate::uar::domain::memory::MemoryMatch>> {
        anyhow::bail!("memory_service_required: attach the runtime MemoryService before searching memory")
    }

    // =========================================================================
    // Knowledge Base Retrieval Methods
    // =========================================================================

    async fn get_knowledge_base(&self, owner_id: &str, id: &str) -> Result<Option<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let row = sqlx::query(namespace.sql("SELECT id, owner_id, name, description, config, created_at, updated_at FROM knowledge_bases WHERE owner_id = $1 AND id = $2"))
        .bind(owner_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            let id: String = row.try_get("id")?;
            let owner_id: String = row.try_get("owner_id")?;
            let name: Option<String> = row.try_get("name")?;
            let description: Option<String> = row.try_get("description")?;
            let config_val: serde_json::Value = row.try_get("config")?;
            let config = serde_json::from_value(config_val)?;
            let created_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("created_at")?;
            let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;

            Ok(Some(KnowledgeBase {
                id,
                owner_id,
                name: name.unwrap_or_default(),
                description,
                config,
                created_at: created_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
                updated_at: updated_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
            }))
        } else {
            Ok(None)
        }
    }

    async fn get_knowledge_base_by_name(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let row = sqlx::query(namespace.sql("SELECT id, owner_id, name, description, config, created_at, updated_at FROM knowledge_bases WHERE owner_id = $1 AND name = $2"))
        .bind(owner_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            let id: String = row.try_get("id")?;
            let owner_id: String = row.try_get("owner_id")?;
            let name: Option<String> = row.try_get("name")?;
            let description: Option<String> = row.try_get("description")?;
            let config_val: serde_json::Value = row.try_get("config")?;
            let config = serde_json::from_value(config_val)?;
            let created_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("created_at")?;
            let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;

            Ok(Some(KnowledgeBase {
                id,
                owner_id,
                name: name.unwrap_or_default(),
                description,
                config,
                created_at: created_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
                updated_at: updated_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
            }))
        } else {
            Ok(None)
        }
    }

    async fn list_knowledge_bases(&self, owner_id: &str) -> Result<Vec<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let rows = sqlx::query(namespace.sql("SELECT id, owner_id, name, description, config, created_at, updated_at FROM knowledge_bases WHERE owner_id = $1 ORDER BY created_at"))
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;

        let mut kbs = Vec::new();
        for row in rows {
            let id: String = row.try_get("id")?;
            let owner_id: String = row.try_get("owner_id")?;
            let name: Option<String> = row.try_get("name")?;
            let description: Option<String> = row.try_get("description")?;
            let config_val: serde_json::Value = row.try_get("config")?;
            let config = serde_json::from_value(config_val)?;
            let created_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("created_at")?;
            let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;

            kbs.push(KnowledgeBase {
                id,
                owner_id,
                name: name.unwrap_or_default(),
                description,
                config,
                created_at: created_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
                updated_at: updated_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
            });
        }
        Ok(kbs)
    }

    async fn delete_knowledge_base(&self, owner_id: &str, id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        // CASCADE will handle chunks and documents
        sqlx::query(namespace.sql("DELETE FROM knowledge_bases WHERE owner_id = $1 AND id = $2"))
            .bind(owner_id)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // =========================================================================
    // Scoped Knowledge Search
    // =========================================================================

    async fn search_knowledge_scoped(
        &self,
        owner_id: &str,
        kb_ids: &[&str],
        query_vec: &[f32],
        limit: usize,
        min_score: f32,
    ) -> Result<Vec<KnowledgeMatch>> {
        ingestion_records::search_in_space(self, owner_id, Some(kb_ids), query_vec, limit, min_score, None).await
    }

    // =========================================================================
    // Document Tracking
    // =========================================================================

    async fn save_document(&self, doc: &KnowledgeDocument) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&doc.owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(&doc.owner_id)?;
        let mut tx = self.pool.begin().await?;
        ingestion_records::lock_writable_kb(&mut tx, namespace, &doc.owner_id, &doc.kb_id).await?;
        let status_str = match &doc.status {
            DocumentStatus::Pending => "pending",
            DocumentStatus::Processing => "processing",
            DocumentStatus::Indexed => "indexed",
            DocumentStatus::Failed { .. } => "failed",
        };
        let error_msg = match &doc.status {
            DocumentStatus::Failed { error } => Some(error.clone()),
            _ => None,
        };

        sqlx::query(namespace.sql(r"
            INSERT INTO knowledge_documents (id, owner_id, kb_id, filename, file_path, mime_type, chunk_count, status, error_message, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), NOW())
            ON CONFLICT (owner_id, id) DO UPDATE SET
                kb_id = EXCLUDED.kb_id,
                filename = EXCLUDED.filename,
                file_path = EXCLUDED.file_path,
                mime_type = EXCLUDED.mime_type,
                chunk_count = EXCLUDED.chunk_count,
                status = EXCLUDED.status,
                error_message = EXCLUDED.error_message,
                updated_at = NOW()
            "))
        .bind(&doc.id)
        .bind(&doc.owner_id)
        .bind(&doc.kb_id)
        .bind(&doc.filename)
        .bind(&doc.file_path)
        .bind(&doc.mime_type)
        .bind(
            i32::try_from(doc.chunk_count)
                .map_err(|err| anyhow::anyhow!("chunk_count exceeds i32: {err}"))?,
        )
        .bind(status_str)
        .bind(error_msg)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn get_document(&self, owner_id: &str, id: &str) -> Result<Option<KnowledgeDocument>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let row = sqlx::query(namespace.sql("SELECT id, owner_id, kb_id, filename, file_path, mime_type, chunk_count, status, error_message, created_at, updated_at FROM knowledge_documents WHERE owner_id = $1 AND id = $2"))
        .bind(owner_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            let id: String = row.try_get("id")?;
            let owner_id: String = row.try_get("owner_id")?;
            let kb_id: String = row.try_get("kb_id")?;
            let filename: String = row.try_get("filename")?;
            let file_path: Option<String> = row.try_get("file_path")?;
            let mime_type: String = row.try_get("mime_type")?;
            let chunk_count: i32 = row.try_get("chunk_count")?;
            let status_str: String = row.try_get("status")?;
            let error_message: Option<String> = row.try_get("error_message")?;
            let created_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("created_at")?;
            let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;

            let status = match status_str.as_str() {
                "processing" => DocumentStatus::Processing,
                "indexed" => DocumentStatus::Indexed,
                "failed" => DocumentStatus::Failed {
                    error: error_message.unwrap_or_default(),
                },
                _ => DocumentStatus::Pending,
            };

            Ok(Some(KnowledgeDocument {
                id,
                owner_id,
                kb_id,
                filename,
                file_path,
                mime_type: Some(mime_type),
                chunk_count: usize::try_from(chunk_count)
                    .map_err(|err| anyhow::anyhow!("chunk_count must be non-negative: {err}"))?,
                status,
                created_at: created_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
                updated_at: updated_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
            }))
        } else {
            Ok(None)
        }
    }

    async fn list_documents(&self, owner_id: &str, kb_id: &str) -> Result<Vec<KnowledgeDocument>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let rows = sqlx::query(namespace.sql("SELECT id, owner_id, kb_id, filename, file_path, mime_type, chunk_count, status, error_message, created_at, updated_at FROM knowledge_documents WHERE owner_id = $1 AND kb_id = $2 ORDER BY created_at"))
        .bind(owner_id)
        .bind(kb_id)
        .fetch_all(&self.pool)
        .await?;

        let mut docs = Vec::new();
        for row in rows {
            let id: String = row.try_get("id")?;
            let owner_id: String = row.try_get("owner_id")?;
            let kb_id: String = row.try_get("kb_id")?;
            let filename: String = row.try_get("filename")?;
            let file_path: Option<String> = row.try_get("file_path")?;
            let mime_type: String = row.try_get("mime_type")?;
            let chunk_count: i32 = row.try_get("chunk_count")?;
            let status_str: String = row.try_get("status")?;
            let error_message: Option<String> = row.try_get("error_message")?;
            let created_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("created_at")?;
            let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;

            let status = match status_str.as_str() {
                "processing" => DocumentStatus::Processing,
                "indexed" => DocumentStatus::Indexed,
                "failed" => DocumentStatus::Failed {
                    error: error_message.unwrap_or_default(),
                },
                _ => DocumentStatus::Pending,
            };

            docs.push(KnowledgeDocument {
                id,
                owner_id,
                kb_id,
                filename,
                file_path,
                mime_type: Some(mime_type),
                chunk_count: usize::try_from(chunk_count)
                    .map_err(|err| anyhow::anyhow!("chunk_count must be non-negative: {err}"))?,
                status,
                created_at: created_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
                updated_at: updated_at.map(|d| d.to_rfc3339()).unwrap_or_default(),
            });
        }
        Ok(docs)
    }

    async fn count_documents(&self, owner_id: &str, kb_id: &str) -> Result<usize> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let row = sqlx::query(namespace.sql("SELECT COUNT(*)::bigint AS c FROM knowledge_documents WHERE owner_id = $1 AND kb_id = $2"))
                .bind(owner_id)
                .bind(kb_id)
                .fetch_one(&self.pool)
                .await?;
        let count: i64 = row.try_get("c")?;
        Ok(usize::try_from(count.max(0)).unwrap_or(0))
    }

    async fn update_document_status(
        &self,
        owner_id: &str,
        doc_id: &str,
        status: &DocumentStatus,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let status_str = match status {
            DocumentStatus::Pending => "pending",
            DocumentStatus::Processing => "processing",
            DocumentStatus::Indexed => "indexed",
            DocumentStatus::Failed { .. } => "failed",
        };
        let error_msg = match status {
            DocumentStatus::Failed { error } => Some(error.clone()),
            _ => None,
        };

        sqlx::query(namespace.sql("UPDATE knowledge_documents SET status = $1, error_message = $2, updated_at = NOW() WHERE owner_id = $3 AND id = $4"))
        .bind(status_str)
        .bind(error_msg)
        .bind(owner_id)
        .bind(doc_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_document(&self, owner_id: &str, doc_id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let Some(document) = self.get_document(owner_id, doc_id).await? else { return Ok(()); };
        let mut tx = self.pool.begin().await?;
        ingestion_records::lock_writable_kb(&mut tx, namespace, owner_id, &document.kb_id).await?;
        // The composite foreign keys revoke source/job/chunks in this same transaction.
        sqlx::query(namespace.sql("DELETE FROM knowledge_documents WHERE owner_id = $1 AND id = $2"))
            .bind(owner_id).bind(doc_id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    // =========================================================================
    // Settings Management
    // =========================================================================

    async fn upsert_settings_type(
        &self,
        st: &crate::uar::settings::schema::SettingsType,
    ) -> Result<uuid::Uuid> {
        // RETURNING id gives us the id that is actually stored: on a fresh insert
        // this equals st.id, but on an ON CONFLICT update the original row keeps
        // its id — callers must use the returned value for FK references.
        let row = sqlx::query(
            r"
            INSERT INTO settings_types (id, name, key, schema, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (key) DO UPDATE SET
                name       = EXCLUDED.name,
                schema     = EXCLUDED.schema,
                updated_at = now()
            RETURNING id
            ",
        )
        .bind(st.id)
        .bind(&st.name)
        .bind(&st.key)
        .bind(&st.schema)
        .bind(st.created_at)
        .bind(st.updated_at)
        .fetch_one(&self.pool)
        .await?;
        let id: uuid::Uuid = row.try_get("id")?;
        Ok(id)
    }

    async fn list_settings_types(&self) -> Result<Vec<crate::uar::settings::schema::SettingsType>> {
        let rows = sqlx::query(
            "SELECT id, name, key, schema, created_at, updated_at FROM settings_types ORDER BY key",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut types = Vec::new();
        for row in rows {
            let id: uuid::Uuid = row.try_get("id")?;
            let name: String = row.try_get("name")?;
            let key: String = row.try_get("key")?;
            let schema: serde_json::Value = row.try_get("schema")?;
            let created_at: chrono::DateTime<chrono::Utc> = row.try_get("created_at")?;
            let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;
            types.push(crate::uar::settings::schema::SettingsType {
                id,
                name,
                key,
                schema,
                created_at,
                updated_at,
            });
        }
        Ok(types)
    }

    async fn get_settings_type(
        &self,
        key: &str,
    ) -> Result<Option<crate::uar::settings::schema::SettingsType>> {
        let row = sqlx::query(
            "SELECT id, name, key, schema, created_at, updated_at FROM settings_types WHERE key = $1",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            let id: uuid::Uuid = row.try_get("id")?;
            let name: String = row.try_get("name")?;
            let key: String = row.try_get("key")?;
            let schema: serde_json::Value = row.try_get("schema")?;
            let created_at: chrono::DateTime<chrono::Utc> = row.try_get("created_at")?;
            let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;
            Ok(Some(crate::uar::settings::schema::SettingsType {
                id,
                name,
                key,
                schema,
                created_at,
                updated_at,
            }))
        } else {
            Ok(None)
        }
    }

    async fn upsert_setting(&self, setting: &crate::uar::settings::schema::Settings) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_setting_mutation(&setting.key).await;
        // Validate data against the JSON Schema before writing.
        // For leaf settings (e.g. "server.port"), the namespace schema describes the full
        // Validate `data` against the JSON Schema for this setting's property.
        // When a dotted key like "server.port" is used, look up only the "port" property
        // sub-schema so that scalar values (e.g. 3000) are validated against {"type":"integer"}
        // rather than the top-level {"type":"object"} namespace schema.
        // If the property is not present in the schema (e.g. free-form keys like
        // "agent_config.orchestrated" or "provider.openai"), skip validation entirely —
        // never fall back to the full namespace schema, which would reject non-object values.
        let type_key = setting.key.split('.').next().unwrap_or("unknown");
        let prop_key = setting.key.splitn(2, '.').nth(1);
        if let Some(st) = self.get_settings_type(type_key).await? {
            let schema_opt: Option<serde_json::Value> = if let Some(prop) = prop_key {
                st.schema
                    .get("properties")
                    .and_then(|p| p.get(prop))
                    .cloned()
                    .or_else(|| st.schema.get("additionalProperties").cloned())
            } else {
                Some(st.schema.clone())
            };
            if let Some(schema) = schema_opt {
                validate_setting_data(&setting.data, &schema, &setting.key)?;
            }
        }

        sqlx::query(
            r"
            INSERT INTO settings (id, settings_type_id, name, key, data, parent_id, created_at, updated_at, source)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            ON CONFLICT (key) DO UPDATE SET
                settings_type_id = EXCLUDED.settings_type_id,
                name             = EXCLUDED.name,
                data             = EXCLUDED.data,
                parent_id        = EXCLUDED.parent_id,
                updated_at       = EXCLUDED.updated_at,
                source           = EXCLUDED.source
            ",
        )
        .bind(setting.id)
        .bind(setting.settings_type_id)
        .bind(&setting.name)
        .bind(&setting.key)
        .bind(&setting.data)
        .bind(setting.parent_id)
        .bind(setting.created_at)
        .bind(setting.updated_at)
        .bind(setting_source_for(setting))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_setting(
        &self,
        key: &str,
    ) -> Result<Option<crate::uar::settings::schema::Settings>> {
        let row = sqlx::query(select_settings!("WHERE key = $1"))
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            Ok(Some(pg_row_to_setting(row)?))
        } else {
            Ok(None)
        }
    }

    async fn compare_and_swap_global_presentation_policy(
        &self,
        expected: &serde_json::Value,
        selection: &crate::uar::domain::policy::ResourceSelection,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        let next = presentations::global_policy_with_presentations(expected, selection)?;
        let result = sqlx::query("UPDATE settings SET data = $1, source = 'api', updated_at = now() WHERE key = 'run_policy.global' AND data = $2")
            .bind(next).bind(expected).execute(&self.pool).await?;
        Ok(result.rows_affected() == 1)
    }

    async fn list_settings(
        &self,
        type_key: Option<&str>,
        parent_id: Option<uuid::Uuid>,
    ) -> Result<Vec<crate::uar::settings::schema::Settings>> {
        // Dynamic query depending on filters.
        let rows = match (type_key, parent_id) {
            (Some(tk), Some(pid)) => {
                let prefix = format!("{tk}.%");
                sqlx::query(select_settings!("WHERE key LIKE $1 AND parent_id = $2 ORDER BY key"))
                .bind(&prefix)
                .bind(pid)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(tk), None) => {
                let prefix = format!("{tk}.%");
                sqlx::query(select_settings!("WHERE key LIKE $1 ORDER BY key"))
                .bind(&prefix)
                .fetch_all(&self.pool)
                .await?
            }
            (None, Some(pid)) => {
                sqlx::query(select_settings!("WHERE parent_id = $1 ORDER BY key"))
                .bind(pid)
                .fetch_all(&self.pool)
                .await?
            }
            (None, None) => {
                sqlx::query(select_settings!("ORDER BY key"))
                    .fetch_all(&self.pool)
                    .await?
            }
        };

        rows.into_iter().map(pg_row_to_setting).collect()
    }

    async fn delete_setting(&self, key: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_setting_mutation(key).await;
        sqlx::query("DELETE FROM settings WHERE key = $1")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // =========================================================================
    // Chat Attachment Storage
    // =========================================================================

    async fn insert_attachment(
        &self,
        meta: &crate::uar::persistence::AttachmentMeta,
    ) -> Result<()> {
        sqlx::query(
            r#"INSERT INTO chat_attachments
               (id, session_id, filename, content_type, file_path, file_size, is_image, text_content, created_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&meta.id)
        .bind(&meta.session_id)
        .bind(&meta.filename)
        .bind(&meta.content_type)
        .bind(&meta.file_path)
        .bind(meta.file_size)
        .bind(meta.is_image)
        .bind(&meta.text_content)
        .bind(meta.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_attachment(
        &self,
        id: &str,
    ) -> Result<Option<crate::uar::persistence::AttachmentMeta>> {
        let row = sqlx::query(
            "SELECT id, session_id, filename, content_type, file_path, file_size, is_image, text_content, created_at
             FROM chat_attachments WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            None => Ok(None),
            Some(r) => Ok(Some(pg_row_to_attachment_meta(r)?)),
        }
    }

    async fn list_attachments_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::uar::persistence::AttachmentMeta>> {
        let rows = sqlx::query(
            "SELECT id, session_id, filename, content_type, file_path, file_size, is_image, text_content, created_at
             FROM chat_attachments WHERE session_id = $1 ORDER BY created_at ASC",
        )
        .bind(session_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(pg_row_to_attachment_meta).collect()
    }

    // Cost Budget History (CH-07)
    async fn record_cost_entry(&self, scope: &str, scope_id: &str, cost_usd: f64) -> Result<()> {
        sqlx::query(
            "INSERT INTO cost_ledger (scope, scope_id, cost_usd, recorded_at) VALUES ($1, $2, $3, NOW())",
        )
        .bind(scope)
        .bind(scope_id)
        .bind(cost_usd)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_cost_history(
        &self,
        scope: &str,
        scope_id: &str,
    ) -> Result<Vec<crate::uar::persistence::CostEntry>> {
        let rows = sqlx::query(
            "SELECT scope, scope_id, cost_usd, recorded_at FROM cost_ledger
             WHERE scope = $1 AND scope_id = $2 ORDER BY recorded_at",
        )
        .bind(scope)
        .bind(scope_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|r| {
                Ok(crate::uar::persistence::CostEntry {
                    scope: r.try_get("scope")?,
                    scope_id: r.try_get("scope_id")?,
                    cost_usd: r.try_get("cost_usd")?,
                    recorded_at: r.try_get("recorded_at")?,
                })
            })
            .collect()
    }
}

// =============================================================================
// Postgres helpers
// =============================================================================

/// Column values for a skill's embedding: an EMPTY slice is SQL NULL (and has
/// no recorded space), otherwise the vector and the space it was produced in.
fn skill_embedding_columns(
    embedding: &[f32],
    space: Option<&crate::uar::domain::knowledge::EmbeddingFingerprint>,
) -> Result<(Option<Vector>, Option<serde_json::Value>)> {
    if embedding.is_empty() {
        return Ok((None, None));
    }
    let fingerprint = space.map(serde_json::to_value).transpose()?;
    Ok((Some(Vector::from(embedding.to_vec())), fingerprint))
}

/// Pre-partition session key form `owner::session`.
fn legacy_session_storage_key(owner_id: &str, session_id: &str) -> String {
    format!("{owner_id}::{session_id}")
}

/// Whether `storage_id` is a recognised key for the session identified by the
/// persisted `owner_id` and `session_id`: the canonical partitioned key, the
/// bare legacy id (anonymous owner only), or the legacy `owner::session` key.
/// The logical identity comes from the stored document, so no key is ever
/// split and decoded ambiguously.
fn session_storage_id_matches(storage_id: &str, owner_id: &str, session_id: &str) -> bool {
    storage_id == crate::uar::persistence::session_storage_key(owner_id, session_id)
        || (owner_id == crate::session::ANONYMOUS_SESSION_OWNER && storage_id == session_id)
        || storage_id == legacy_session_storage_key(owner_id, session_id)
}

/// Provenance persisted for a setting write: the manager marks API mutations by
/// supplying `updated_at`; bootstrap and config reconciliation leave it unset.
/// This is the same rule SurrealDB applies by storing `updated_at` verbatim.
fn setting_source_for(setting: &crate::uar::settings::schema::Settings) -> &'static str {
    if setting.updated_at.is_some() {
        "api"
    } else {
        "config"
    }
}

fn pg_row_to_setting(row: sqlx::postgres::PgRow) -> Result<crate::uar::settings::schema::Settings> {
    let id: uuid::Uuid = row.try_get("id")?;
    let settings_type_id: uuid::Uuid = row.try_get("settings_type_id")?;
    let name: String = row.try_get("name")?;
    let key: String = row.try_get("key")?;
    let data: serde_json::Value = row.try_get("data")?;
    let parent_id: Option<uuid::Uuid> = row.try_get("parent_id")?;
    let created_at: chrono::DateTime<chrono::Utc> = row.try_get("created_at")?;
    let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at")?;
    Ok(crate::uar::settings::schema::Settings {
        id,
        settings_type_id,
        name,
        key,
        data,
        parent_id,
        created_at,
        updated_at,
    })
}

fn pg_row_to_attachment_meta(
    row: sqlx::postgres::PgRow,
) -> Result<crate::uar::persistence::AttachmentMeta> {
    Ok(crate::uar::persistence::AttachmentMeta {
        id: row.try_get("id")?,
        session_id: row.try_get("session_id")?,
        filename: row.try_get("filename")?,
        content_type: row.try_get("content_type")?,
        file_path: row.try_get("file_path")?,
        file_size: row.try_get("file_size")?,
        is_image: row.try_get("is_image")?,
        text_content: row.try_get("text_content")?,
        created_at: row.try_get("created_at")?,
    })
}

/// Validate `data` against a JSON Schema using the `jsonschema` crate (v0.29 API).
fn validate_setting_data(
    data: &serde_json::Value,
    schema: &serde_json::Value,
    setting_key: &str,
) -> Result<()> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|e| anyhow::anyhow!("Invalid JSON Schema for setting '{setting_key}': {e}"))?;
    let errors: Vec<String> = validator.iter_errors(data).map(|e| e.to_string()).collect();
    if !errors.is_empty() {
        return Err(anyhow::anyhow!(
            "Setting '{}' data failed JSON Schema validation:\n{}",
            setting_key,
            errors.join("\n")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting(updated_at: Option<chrono::DateTime<chrono::Utc>>) -> crate::uar::settings::schema::Settings {
        crate::uar::settings::schema::Settings {
            id: uuid::Uuid::nil(),
            settings_type_id: uuid::Uuid::nil(),
            name: "Port".to_string(),
            key: "server.port".to_string(),
            data: serde_json::json!(8080),
            parent_id: None,
            created_at: chrono::Utc::now(),
            updated_at,
        }
    }

    #[test]
    fn config_write_has_config_source_and_api_write_has_api_source() {
        assert_eq!(setting_source_for(&setting(None)), "config");
        assert_eq!(setting_source_for(&setting(Some(chrono::Utc::now()))), "api");
    }

    #[test]
    fn session_storage_id_accepts_canonical_bare_anonymous_and_legacy_owner_keys() {
        let canonical = crate::uar::persistence::session_storage_key("alice", "s1");
        assert!(session_storage_id_matches(&canonical, "alice", "s1"));
        assert!(session_storage_id_matches("alice::s1", "alice", "s1"));
        assert!(session_storage_id_matches("s1", crate::session::ANONYMOUS_SESSION_OWNER, "s1"));
    }

    #[test]
    fn session_storage_id_rejects_a_key_belonging_to_another_identity() {
        assert!(!session_storage_id_matches("s1", "alice", "s1"));
        assert!(!session_storage_id_matches("alice::s2", "alice", "s1"));
        assert!(!session_storage_id_matches("bob::s1", "alice", "s1"));
    }

    #[test]
    fn empty_embedding_has_no_vector_and_no_recorded_space() {
        let space = crate::uar::domain::knowledge::EmbeddingFingerprint {
            backend: "test".to_string(),
            model: "m".to_string(),
            dimension: 3,
        };
        let (vector, fingerprint) = skill_embedding_columns(&[], Some(&space)).unwrap();
        assert!(vector.is_none() && fingerprint.is_none());
        let (vector, fingerprint) = skill_embedding_columns(&[0.1, 0.2, 0.3], Some(&space)).unwrap();
        assert!(vector.is_some());
        assert_eq!(fingerprint.unwrap()["dimension"], 3);
    }
}
