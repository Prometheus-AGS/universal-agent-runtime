//! Non-durable persistence for minimal deployments and deterministic tests.

use crate::uar::persistence::knowledge_namespace::KnowledgeNamespace;

use std::{collections::HashMap, sync::RwLock};

use crate::uar::a2ui::presentations::{Presentation, PresentationDraft};
use crate::uar::persistence::presentations::{self, PresentationStoreError};
use anyhow::{Context, Result};
use async_trait::async_trait;
use uuid::Uuid;

use crate::uar::persistence::agent_threads::{
    self, AgentThreadStoreError, CanonicalToolReceipt, PersistedAgentThread,
};
use crate::uar::persistence::approval_decisions::{ApprovalRecord, ApprovalState};
use crate::uar::persistence::tool_admission::ToolAdmissionEvidence;
use crate::uar::runtime::thread::{AgentEdge, AgentThread};

use crate::{
    session::Session,
    uar::{
        domain::{
            artifact::AgentArtifact,
            knowledge::{
                DocumentStatus, KnowledgeBase, KnowledgeChunk, KnowledgeDocument, KnowledgeMatch,
            },
            memory::{Memory, MemoryMatch},
            policy::ConversationPolicyRecord,
            prompt_caching::UserPromptCachingSettings,
            skills::{Skill, SkillMatch},
        },
        persistence::{CostEntry, DurableStoreEligibility, PersistenceLayer},
        settings::schema::{Settings, SettingsType},
    },
};

/// Process-local persistence. All state is discarded on shutdown.
#[derive(Debug, Default)]
pub struct InMemoryProvider {
    presentations: RwLock<HashMap<String, Presentation>>,
    sessions: RwLock<HashMap<String, Session>>,
    conversation_policies: RwLock<HashMap<String, ConversationPolicyRecord>>,
    principal_conversation_policies: RwLock<HashMap<String, ConversationPolicyRecord>>,
    user_prompt_caching_settings: RwLock<HashMap<String, UserPromptCachingSettings>>,
    skills: RwLock<HashMap<String, Skill>>,
    knowledge_bases: RwLock<HashMap<String, KnowledgeBase>>,
    chunks: RwLock<HashMap<String, KnowledgeChunk>>,
    documents: RwLock<HashMap<String, KnowledgeDocument>>,
    principal_knowledge_bases: RwLock<HashMap<String, KnowledgeBase>>,
    principal_chunks: RwLock<HashMap<String, KnowledgeChunk>>,
    principal_documents: RwLock<HashMap<String, KnowledgeDocument>>,
    agents: RwLock<HashMap<String, AgentArtifact>>,
    agent_threads: RwLock<AgentThreadStore>,
    canonical_tool_receipts: RwLock<HashMap<String, Vec<CanonicalToolReceipt>>>,
    approval_records: RwLock<HashMap<String, ApprovalRecord>>,
    tool_admission_evidence: RwLock<HashMap<String, Vec<ToolAdmissionEvidence>>>,
    memories: RwLock<Vec<Memory>>,
    cost_ledger: RwLock<Vec<CostEntry>>,
    /// Registered settings types keyed by their slug (e.g. `run_policy`).
    settings_types: RwLock<HashMap<String, SettingsType>>,
    /// Setting values keyed by their dotted key (e.g. `run_policy.global`).
    settings: RwLock<HashMap<String, Settings>>,
}

/// One lock covers records and edges so a reader cannot observe a half-spawn.
#[derive(Debug, Default)]
struct AgentThreadStore {
    threads: HashMap<String, PersistedAgentThread>,
    edges: HashMap<String, AgentEdge>,
}

impl InMemoryProvider {
    /// Create an empty, non-durable provider.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Validate a setting's data against a JSON Schema, mirroring the durable
/// providers so the in-memory provider honors the same write contract.
fn validate_setting_against_schema(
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

fn read<T>(lock: &RwLock<T>) -> Result<std::sync::RwLockReadGuard<'_, T>> {
    lock.read()
        .map_err(|_| anyhow::anyhow!("in-memory persistence read lock poisoned"))
}

fn write<T>(lock: &RwLock<T>) -> Result<std::sync::RwLockWriteGuard<'_, T>> {
    lock.write()
        .map_err(|_| anyhow::anyhow!("in-memory persistence write lock poisoned"))
}

#[async_trait]
impl PersistenceLayer for InMemoryProvider {
    fn durable_store_eligibility(&self) -> DurableStoreEligibility {
        DurableStoreEligibility::UnsupportedBackend
    }
    async fn next_ingestion_due_at(&self) -> Result<Option<i64>> {
        Ok(None)
    }
    async fn create_approval_record(&self, record: &ApprovalRecord) -> Result<()> {
        anyhow::ensure!(
            record.state == ApprovalState::Pending && record.decision.is_none(),
            "New approval must be pending"
        );
        let mut records = write(&self.approval_records)?;
        anyhow::ensure!(
            !records.contains_key(&record.storage_key()),
            "Approval already exists"
        );
        records.insert(record.storage_key(), record.clone());
        Ok(())
    }
    async fn transition_approval_record(
        &self,
        before: &ApprovalRecord,
        after: &ApprovalRecord,
    ) -> Result<bool> {
        before.validate_transition(after)?;
        let mut records = write(&self.approval_records)?;
        if records.get(&before.storage_key()) != Some(before) {
            return Ok(false);
        }
        if matches!(after.state, ApprovalState::Approved | ApprovalState::Denied)
            && before.expires_at <= chrono::Utc::now()
        {
            records.insert(before.storage_key(), before.expire());
            return Ok(false);
        }
        records.insert(before.storage_key(), after.clone());
        Ok(true)
    }
    async fn list_approval_records(&self, owner: &str, run: &str) -> Result<Vec<ApprovalRecord>> {
        Ok(read(&self.approval_records)?
            .values()
            .filter(|record| record.owner_key == owner && record.root_run_id == run)
            .cloned()
            .collect())
    }

    async fn record_cost_entry(&self, scope: &str, scope_id: &str, cost_usd: f64) -> Result<()> {
        write(&self.cost_ledger)?.push(CostEntry {
            scope: scope.to_string(),
            scope_id: scope_id.to_string(),
            cost_usd,
            recorded_at: chrono::Utc::now(),
        });
        Ok(())
    }

    async fn list_cost_history(&self, scope: &str, scope_id: &str) -> Result<Vec<CostEntry>> {
        Ok(read(&self.cost_ledger)?
            .iter()
            .filter(|e| e.scope == scope && e.scope_id == scope_id)
            .cloned()
            .collect())
    }

    async fn create_presentation(
        &self,
        owner_id: &str,
        draft: &PresentationDraft,
    ) -> Result<Presentation> {
        let record = presentations::new_record(owner_id, draft)?;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &record.id);
        let mut records = write(&self.presentations)?;
        match records.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(record.clone());
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                return Err(PresentationStoreError::Conflict.into());
            }
        }
        Ok(record)
    }

    async fn get_presentation(&self, owner_id: &str, id: &str) -> Result<Option<Presentation>> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        Ok(read(&self.presentations)?.get(&key).cloned())
    }

    async fn list_presentations(&self, owner_id: &str) -> Result<Vec<Presentation>> {
        let mut records: Vec<_> = read(&self.presentations)?
            .values()
            .filter(|record| record.owner_id == owner_id)
            .cloned()
            .collect();
        records.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(records)
    }

    async fn update_presentation(
        &self,
        owner_id: &str,
        id: &str,
        expected_revision: u64,
        draft: &PresentationDraft,
    ) -> Result<Presentation> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        let mut records = write(&self.presentations)?;
        let current = records.get(&key).ok_or(PresentationStoreError::NotFound)?;
        let next = presentations::next_record(current, expected_revision, draft)?;
        records.insert(key, next.clone());
        Ok(next)
    }

    async fn delete_presentation(
        &self,
        owner_id: &str,
        id: &str,
        expected_revision: u64,
    ) -> Result<()> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        let mut records = write(&self.presentations)?;
        let current = records.get(&key).ok_or(PresentationStoreError::NotFound)?;
        if current.revision != expected_revision {
            return Err(PresentationStoreError::Conflict.into());
        }
        records.remove(&key);
        Ok(())
    }

    async fn create_agent_root(
        &self,
        owner_id: &str,
        thread: &AgentThread,
    ) -> Result<PersistedAgentThread> {
        let record = agent_threads::new_root(owner_id, thread)?;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &thread.thread_id);
        let mut store = write(&self.agent_threads)?;
        if store.threads.contains_key(&key)
            || store.threads.values().any(|existing| {
                existing.thread.owner_id == owner_id
                    && existing.thread.root_run_id == thread.root_run_id
                    && existing.thread.canonical_path == thread.canonical_path
            })
        {
            return Err(AgentThreadStoreError::AlreadyExists.into());
        }
        store.threads.insert(key, record.clone());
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
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &thread.thread_id);
        let parent_key = crate::uar::persistence::tenant_storage_key(owner_id, parent_id);
        let root_key =
            crate::uar::persistence::tenant_storage_key(owner_id, &thread.root_thread_id);
        let mut store = write(&self.agent_threads)?;
        let parent = store
            .threads
            .get(&parent_key)
            .ok_or(AgentThreadStoreError::NotFound)?;
        let root = store
            .threads
            .get(&root_key)
            .ok_or(AgentThreadStoreError::NotFound)?;
        let record = agent_threads::new_child(owner_id, thread, edge, parent, root)?;
        if store.threads.contains_key(&key)
            || store.edges.contains_key(&key)
            || store.threads.values().any(|existing| {
                existing.thread.owner_id == owner_id
                    && existing.thread.root_run_id == thread.root_run_id
                    && existing.thread.canonical_path == thread.canonical_path
            })
        {
            return Err(AgentThreadStoreError::AlreadyExists.into());
        }
        store.threads.insert(key.clone(), record.clone());
        store.edges.insert(key, edge.clone());
        Ok(record)
    }

    async fn load_agent_thread(
        &self,
        owner_id: &str,
        thread_id: &str,
    ) -> Result<Option<PersistedAgentThread>> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, thread_id);
        let record = read(&self.agent_threads)?.threads.get(&key).cloned();
        if let Some(record) = &record {
            agent_threads::validate_lookup(record, owner_id, thread_id)?;
        }
        Ok(record)
    }

    async fn update_agent_thread(
        &self,
        owner_id: &str,
        expected_revision: u64,
        thread: &AgentThread,
    ) -> Result<PersistedAgentThread> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &thread.thread_id);
        let mut store = write(&self.agent_threads)?;
        let current = store
            .threads
            .get(&key)
            .ok_or(AgentThreadStoreError::NotFound)?;
        let next = agent_threads::next_record(owner_id, current, expected_revision, thread)?;
        store.threads.insert(key, next.clone());
        Ok(next)
    }

    async fn list_agent_threads(
        &self,
        owner_id: &str,
        root_run_id: &str,
    ) -> Result<Vec<PersistedAgentThread>> {
        let records = read(&self.agent_threads)?
            .threads
            .values()
            .filter(|record| {
                record.thread.owner_id == owner_id && record.thread.root_run_id == root_run_id
            })
            .cloned()
            .collect();
        Ok(agent_threads::ordered_threads(
            records,
            owner_id,
            root_run_id,
        )?)
    }

    async fn list_agent_edges(&self, owner_id: &str, root_run_id: &str) -> Result<Vec<AgentEdge>> {
        let store = read(&self.agent_threads)?;
        let records = store
            .threads
            .values()
            .filter(|record| {
                record.thread.owner_id == owner_id && record.thread.root_run_id == root_run_id
            })
            .cloned()
            .collect();
        let records = agent_threads::ordered_threads(records, owner_id, root_run_id)?;
        let edges = store
            .edges
            .values()
            .filter(|edge| edge.owner_id == owner_id && edge.root_run_id == root_run_id)
            .cloned()
            .collect();
        Ok(agent_threads::ordered_edges(
            edges,
            &records,
            owner_id,
            root_run_id,
        )?)
    }

    async fn save_canonical_tool_receipt(
        &self,
        receipt: &CanonicalToolReceipt,
    ) -> Result<CanonicalToolReceipt> {
        let key = crate::uar::persistence::tenant_storage_key(&receipt.owner_id, &receipt.run_id);
        let mut runs = write(&self.canonical_tool_receipts)?;
        let receipts = runs.entry(key).or_default();
        let stored = agent_threads::prepare_canonical_receipt(receipts, receipt)?;
        if !receipts
            .iter()
            .any(|existing| existing.call_id == stored.call_id)
        {
            receipts.push(stored.clone());
        }
        Ok(stored)
    }

    async fn list_canonical_tool_receipts(
        &self,
        owner_id: &str,
        run_id: &str,
    ) -> Result<Vec<CanonicalToolReceipt>> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, run_id);
        let receipts = read(&self.canonical_tool_receipts)?
            .get(&key)
            .cloned()
            .unwrap_or_default();
        Ok(agent_threads::ordered_canonical_receipts(
            receipts, owner_id, run_id,
        )?)
    }

    async fn save_tool_admission_evidence(
        &self,
        evidence: &ToolAdmissionEvidence,
    ) -> Result<ToolAdmissionEvidence> {
        evidence.validate()?;
        let mut owners = write(&self.tool_admission_evidence)?;
        let records = owners.entry(evidence.owner_id.clone()).or_default();
        if let Some(stored) = records.iter().find(|stored| {
            stored.invocation_id == evidence.invocation_id && stored.state == evidence.state
        }) {
            anyhow::ensure!(stored == evidence, "Conflicting tool admission evidence");
            return Ok(stored.clone());
        }
        records.push(evidence.clone());
        records.sort_by(|left, right| {
            left.occurred_at
                .cmp(&right.occurred_at)
                .then_with(|| left.evidence_id.cmp(&right.evidence_id))
        });
        Ok(evidence.clone())
    }

    async fn list_tool_admission_evidence(
        &self,
        owner_id: &str,
    ) -> Result<Vec<ToolAdmissionEvidence>> {
        Ok(read(&self.tool_admission_evidence)?
            .get(owner_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn save_session(&self, session: &Session) -> Result<()> {
        let key = crate::uar::persistence::session_storage_key(session.owner_id(), session.id());
        let next = session.to_state();
        let mut sessions = write(&self.sessions)?;
        // Store and return independent snapshots so a live handle cannot bypass this save boundary.
        let committed = sessions.get(&key);
        if next.is_history_protected() {
            next.validate_save_over(committed.map(Session::to_state).as_ref())?;
        } else {
            anyhow::ensure!(
                !committed.is_some_and(|stored| stored.protected_history_provenance().is_some()),
                "protected history save conflict"
            );
        }
        sessions.insert(key, Session::from_state(next));
        Ok(())
    }
    async fn load_session(&self, owner_id: &str, id: &str) -> Result<Option<Session>> {
        let key = crate::uar::persistence::session_storage_key(owner_id, id);
        Ok(read(&self.sessions)?.get(&key).map(Session::detached_copy))
    }

    async fn list_sessions(&self, owner_id: &str) -> Result<Vec<Session>> {
        let mut sessions = read(&self.sessions)?
            .values()
            .filter(|session| session.owner_id() == owner_id)
            .map(Session::detached_copy)
            .collect::<Vec<_>>();
        sessions.sort_by(|left, right| left.id().cmp(right.id()));
        Ok(sessions)
    }

    async fn delete_session(&self, owner_id: &str, id: &str) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let key = crate::uar::persistence::session_storage_key(owner_id, id);
        let existed = write(&self.sessions)?.remove(&key).is_some();
        // Cascade: conversation policy (conversation_id often matches session_id).
        let policy_key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        if existed {
            if owner_id == crate::session::ANONYMOUS_SESSION_OWNER {
                write(&self.conversation_policies)?.remove(&policy_key);
            } else {
                write(&self.principal_conversation_policies)?.remove(&policy_key);
            }
        }
        // Tool admission evidence is owner-scoped audit data; we skip cascade
        // here to avoid erasing evidence belonging to other sessions.
        Ok(existed)
    }

    async fn list_expired_sessions(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(String, String)>> {
        let sessions = read(&self.sessions)?;
        let mut expired = Vec::new();
        for session in sessions.values() {
            let state = session.to_state();
            if let Ok(last_activity) = chrono::DateTime::parse_from_rfc3339(&state.last_activity) {
                if last_activity < cutoff {
                    expired.push((state.owner_id, state.id));
                }
            }
        }
        Ok(expired)
    }

    async fn save_conversation_policy(&self, record: &ConversationPolicyRecord) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&record.owner_id).await;
        let key =
            crate::uar::persistence::tenant_storage_key(&record.owner_id, &record.conversation_id);
        write(&self.conversation_policies)?.insert(key, record.clone());
        Ok(())
    }
    async fn load_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Option<ConversationPolicyRecord>> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, conversation_id);
        Ok(read(&self.conversation_policies)?.get(&key).cloned())
    }
    async fn delete_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let key = crate::uar::persistence::tenant_storage_key(owner_id, conversation_id);
        write(&self.conversation_policies)?.remove(&key);
        Ok(())
    }
    async fn save_principal_conversation_policy(
        &self,
        record: &ConversationPolicyRecord,
        expected: Option<&crate::uar::domain::policy::RunPolicy>,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&record.owner_id).await;
        let key =
            crate::uar::persistence::tenant_storage_key(&record.owner_id, &record.conversation_id);
        let mut policies = write(&self.principal_conversation_policies)?;
        if policies.get(&key).map(|current| &current.policy) != expected {
            return Ok(false);
        }
        policies.insert(key, record.clone());
        Ok(true)
    }
    async fn load_principal_conversation_policy(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Option<ConversationPolicyRecord>> {
        let key = crate::uar::persistence::tenant_storage_key(owner_id, conversation_id);
        Ok(read(&self.principal_conversation_policies)?
            .get(&key)
            .cloned())
    }
    async fn save_user_prompt_caching_settings(
        &self,
        settings: &UserPromptCachingSettings,
    ) -> Result<()> {
        write(&self.user_prompt_caching_settings)?
            .insert(settings.user_id.clone(), settings.clone());
        Ok(())
    }
    async fn load_user_prompt_caching_settings(
        &self,
        principal_id: &str,
    ) -> Result<Option<UserPromptCachingSettings>> {
        Ok(read(&self.user_prompt_caching_settings)?
            .get(principal_id)
            .cloned())
    }
    async fn save_skill(&self, skill: &Skill, _embedding: &[f32]) -> Result<()> {
        write(&self.skills)?.insert(skill.skill_id.clone(), skill.clone());
        Ok(())
    }
    async fn create_skill_if_absent(&self, skill: &Skill, _embedding: &[f32]) -> Result<bool> {
        let mut skills = write(&self.skills)?;
        if skills.contains_key(&skill.skill_id) {
            return Ok(false);
        }
        skills.insert(skill.skill_id.clone(), skill.clone());
        Ok(true)
    }
    async fn update_skill_selection(
        &self,
        skill_id: &str,
        enabled: bool,
        scoped_config: &[crate::uar::domain::skills::ScopedSkillConfig],
    ) -> Result<bool> {
        let mut skills = write(&self.skills)?;
        let Some(skill) = skills.get_mut(skill_id) else {
            return Ok(false);
        };
        skill.enabled = enabled;
        skill.scoped_config = scoped_config.to_vec();
        Ok(true)
    }

    async fn search_skills(&self, _query_vec: &[f32], _limit: usize) -> Result<Vec<SkillMatch>> {
        Ok(Vec::new())
    }
    async fn load_skill(&self, id: &str) -> Result<Option<Skill>> {
        Ok(read(&self.skills)?.get(id).cloned())
    }

    async fn list_skills(&self) -> Result<Vec<Skill>> {
        Ok(read(&self.skills)?.values().cloned().collect())
    }
    async fn delete_skill(&self, id: &str) -> Result<()> {
        write(&self.skills)?.remove(id);
        Ok(())
    }
    async fn save_knowledge_base(&self, kb: &KnowledgeBase) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&kb.owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(&kb.owner_id)?;
        let knowledge_bases = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_knowledge_bases
        } else {
            &self.knowledge_bases
        };
        let key = crate::uar::persistence::tenant_storage_key(&kb.owner_id, &kb.id);
        write(knowledge_bases)?.insert(key, kb.clone());
        Ok(())
    }
    async fn get_knowledge_base(&self, owner_id: &str, id: &str) -> Result<Option<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let knowledge_bases = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_knowledge_bases
        } else {
            &self.knowledge_bases
        };
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        Ok(read(knowledge_bases)?.get(&key).cloned())
    }
    async fn get_knowledge_base_by_name(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let knowledge_bases = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_knowledge_bases
        } else {
            &self.knowledge_bases
        };
        Ok(read(knowledge_bases)?
            .values()
            .find(|kb| kb.owner_id == owner_id && kb.name == name)
            .cloned())
    }
    async fn list_knowledge_bases(&self, owner_id: &str) -> Result<Vec<KnowledgeBase>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let knowledge_bases = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_knowledge_bases
        } else {
            &self.knowledge_bases
        };
        Ok(read(knowledge_bases)?
            .values()
            .filter(|kb| kb.owner_id == owner_id)
            .cloned()
            .collect())
    }
    async fn delete_knowledge_base(&self, owner_id: &str, id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let documents = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_documents
        } else {
            &self.documents
        };
        let chunks = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_chunks
        } else {
            &self.chunks
        };
        let knowledge_bases = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_knowledge_bases
        } else {
            &self.knowledge_bases
        };
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        write(knowledge_bases)?.remove(&key);
        write(chunks)?.retain(|_, chunk| chunk.owner_id != owner_id || chunk.kb_id != id);
        write(documents)?
            .retain(|_, document| document.owner_id != owner_id || document.kb_id != id);
        Ok(())
    }
    async fn get_knowledge_chunk(&self, owner_id: &str, id: uuid::Uuid) -> Result<Option<KnowledgeChunk>> {
        let chunks = if KnowledgeNamespace::for_owner(owner_id)? == KnowledgeNamespace::PrincipalV1 {
            &self.principal_chunks
        } else {
            &self.chunks
        };
        let key = crate::uar::persistence::tenant_storage_key(owner_id, &id.to_string());
        Ok(read(chunks)?.get(&key).filter(|chunk| chunk.owner_id == owner_id && chunk.id == id).cloned())
    }

    async fn save_chunk(&self, chunk: &KnowledgeChunk) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&chunk.owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(&chunk.owner_id)?;
        let chunks = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_chunks
        } else {
            &self.chunks
        };
        let key =
            crate::uar::persistence::tenant_storage_key(&chunk.owner_id, &chunk.id.to_string());
        write(chunks)?.insert(key, chunk.clone());
        Ok(())
    }
    async fn search_knowledge(
        &self,
        owner_id: &str,
        _query_vec: &[f32],
        limit: usize,
        min_score: f32,
    ) -> Result<Vec<KnowledgeMatch>> {
        self.search_knowledge_scoped(owner_id, &[], _query_vec, limit, min_score)
            .await
    }
    async fn search_knowledge_scoped(
        &self,
        owner_id: &str,
        kb_ids: &[&str],
        _query_vec: &[f32],
        limit: usize,
        _min_score: f32,
    ) -> Result<Vec<KnowledgeMatch>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let chunks = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_chunks
        } else {
            &self.chunks
        };
        Ok(read(chunks)?
            .values()
            .filter(|chunk| {
                chunk.owner_id == owner_id
                    && (kb_ids.is_empty() || kb_ids.contains(&chunk.kb_id.as_str()))
            })
            .take(limit)
            .cloned()
            .map(|chunk| KnowledgeMatch { chunk, score: 0.0 })
            .collect())
    }
    async fn save_document(&self, doc: &KnowledgeDocument) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(&doc.owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(&doc.owner_id)?;
        let documents = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_documents
        } else {
            &self.documents
        };
        let key = crate::uar::persistence::tenant_storage_key(&doc.owner_id, &doc.id);
        write(documents)?.insert(key, doc.clone());
        Ok(())
    }
    async fn get_document(&self, owner_id: &str, id: &str) -> Result<Option<KnowledgeDocument>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let documents = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_documents
        } else {
            &self.documents
        };
        let key = crate::uar::persistence::tenant_storage_key(owner_id, id);
        Ok(read(documents)?.get(&key).cloned())
    }
    async fn list_documents(&self, owner_id: &str, kb_id: &str) -> Result<Vec<KnowledgeDocument>> {
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let documents = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_documents
        } else {
            &self.documents
        };
        Ok(read(documents)?
            .values()
            .filter(|doc| doc.owner_id == owner_id && doc.kb_id == kb_id)
            .cloned()
            .collect())
    }
    async fn update_document_status(
        &self,
        owner_id: &str,
        doc_id: &str,
        status: &DocumentStatus,
    ) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let documents = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_documents
        } else {
            &self.documents
        };
        let key = crate::uar::persistence::tenant_storage_key(owner_id, doc_id);
        write(documents)?
            .get_mut(&key)
            .context("document not found")?
            .status = status.clone();
        Ok(())
    }
    async fn delete_document(&self, owner_id: &str, doc_id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_mutation(owner_id).await;
        let namespace = KnowledgeNamespace::for_owner(owner_id)?;
        let documents = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_documents
        } else {
            &self.documents
        };
        let chunks = if namespace == KnowledgeNamespace::PrincipalV1 {
            &self.principal_chunks
        } else {
            &self.chunks
        };
        let key = crate::uar::persistence::tenant_storage_key(owner_id, doc_id);
        write(documents)?.remove(&key);
        write(chunks)?.retain(|_, chunk| {
            chunk.owner_id != owner_id || chunk.document_id.as_deref() != Some(doc_id)
        });
        Ok(())
    }
    async fn save_agent(&self, agent: &AgentArtifact) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        write(&self.agents)?.insert(agent.id.clone(), agent.clone());
        Ok(())
    }
    async fn load_agent(&self, id: &str) -> Result<Option<AgentArtifact>> {
        Ok(read(&self.agents)?.get(id).cloned())
    }
    async fn save_agent_if_unchanged(
        &self,
        expected: &AgentArtifact,
        updated: &AgentArtifact,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        anyhow::ensure!(expected.id == updated.id, "Agent update identity mismatch");
        let mut agents = write(&self.agents)?;
        let Some(current) = agents.get(&expected.id) else {
            return Ok(false);
        };
        if serde_json::to_value(current)? != serde_json::to_value(expected)? {
            return Ok(false);
        }
        agents.insert(updated.id.clone(), updated.clone());
        Ok(true)
    }

    async fn load_agent_by_name(&self, name: &str) -> Result<Option<AgentArtifact>> {
        Ok(read(&self.agents)?
            .values()
            .find(|agent| agent.metadata.title == name)
            .cloned())
    }
    async fn list_agents(&self) -> Result<Vec<AgentArtifact>> {
        Ok(read(&self.agents)?.values().cloned().collect())
    }
    async fn delete_agent(&self, id: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        write(&self.agents)?.remove(id);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Settings storage
    //
    // The default trait methods are no-ops; the in-memory provider implements
    // real storage so the embedded admin surface (typed settings get/set) and
    // the Global run-policy scope work against in-process persistence. On a key
    // conflict the original type's id is preserved, matching the durable
    // providers' `ON CONFLICT` semantics.
    // -------------------------------------------------------------------------
    async fn upsert_settings_type(&self, st: &SettingsType) -> Result<Uuid> {
        let mut types = write(&self.settings_types)?;
        let actual_id = types.get(&st.key).map_or(st.id, |existing| existing.id);
        let stored = SettingsType {
            id: actual_id,
            ..st.clone()
        };
        types.insert(st.key.clone(), stored);
        Ok(actual_id)
    }

    async fn list_settings_types(&self) -> Result<Vec<SettingsType>> {
        Ok(read(&self.settings_types)?.values().cloned().collect())
    }

    async fn get_settings_type(&self, key: &str) -> Result<Option<SettingsType>> {
        Ok(read(&self.settings_types)?.get(key).cloned())
    }

    async fn upsert_setting(&self, setting: &Settings) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_setting_mutation(&setting.key).await;
        // Validate against the leaf property schema extracted from the parent
        // type, mirroring the durable providers. Keys are dotted: `run_policy.global`
        // → type key `run_policy`, leaf key `global`. Validate only when a matching
        // leaf schema exists so namespace-level schemas without a 1:1 property map
        // do not cause false failures.
        let type_key = setting.key.split('.').next().unwrap_or("unknown");
        let leaf_key = setting.key.splitn(2, '.').nth(1).unwrap_or(&setting.key);
        if let Some(st) = read(&self.settings_types)?.get(type_key).cloned()
            && let Some(leaf_schema) = st
                .schema
                .get("properties")
                .and_then(|props| props.get(leaf_key))
                .or_else(|| st.schema.get("additionalProperties"))
        {
            validate_setting_against_schema(&setting.data, leaf_schema, &setting.key)?;
        }
        write(&self.settings)?.insert(setting.key.clone(), setting.clone());
        Ok(())
    }

    async fn get_setting(&self, key: &str) -> Result<Option<Settings>> {
        Ok(read(&self.settings)?.get(key).cloned())
    }

    async fn compare_and_swap_global_presentation_policy(
        &self,
        expected: &serde_json::Value,
        selection: &crate::uar::domain::policy::ResourceSelection,
    ) -> Result<bool> {
        let _mutation = crate::uar::rag::authority::knowledge_catalog_mutation().await;
        let next = presentations::global_policy_with_presentations(expected, selection)?;
        let mut settings = write(&self.settings)?;
        let Some(setting) = settings.get_mut("run_policy.global") else {
            return Ok(false);
        };
        if setting.data != *expected {
            return Ok(false);
        }
        setting.data = next;
        setting.updated_at = Some(chrono::Utc::now());
        Ok(true)
    }

    async fn list_settings(
        &self,
        type_key: Option<&str>,
        parent_id: Option<Uuid>,
    ) -> Result<Vec<Settings>> {
        Ok(read(&self.settings)?
            .values()
            .filter(|s| {
                let type_ok = type_key.is_none_or(|tk| s.key.starts_with(&format!("{tk}.")));
                let parent_ok = parent_id.is_none_or(|pid| s.parent_id == Some(pid));
                type_ok && parent_ok
            })
            .cloned()
            .collect())
    }

    async fn delete_setting(&self, key: &str) -> Result<()> {
        let _mutation = crate::uar::rag::authority::knowledge_setting_mutation(key).await;
        write(&self.settings)?.remove(key);
        Ok(())
    }

    async fn save_memory(&self, memory: &Memory) -> Result<()> {
        write(&self.memories)?.push(memory.clone());
        Ok(())
    }
    async fn search_memory(
        &self,
        _agent_id: Option<&str>,
        _query_vec: &[f32],
        _limit: usize,
        _min_score: f32,
    ) -> Result<Vec<MemoryMatch>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical_receipt(
        owner_id: &str,
        run_id: &str,
        sequence: u64,
        call_id: &str,
        value: &str,
    ) -> CanonicalToolReceipt {
        CanonicalToolReceipt::acquire(
            owner_id,
            run_id,
            sequence,
            call_id,
            "fixture.tool",
            crate::uar::persistence::agent_threads::CanonicalReceiptSource::Native,
            serde_json::json!({"value": value}),
            [],
            true,
            0,
        )
        .expect("fixture receipt should be valid")
    }

    #[tokio::test]
    async fn canonical_receipts_are_ordered_partitioned_and_immutable() {
        let provider = InMemoryProvider::new();
        let later = canonical_receipt("alice", "run-1", 2, "call-2", "later");
        let first = canonical_receipt("alice", "run-1", 1, "call-1", "first");

        provider.save_canonical_tool_receipt(&later).await.unwrap();
        provider.save_canonical_tool_receipt(&first).await.unwrap();
        assert_eq!(
            provider.save_canonical_tool_receipt(&first).await.unwrap(),
            first
        );
        let receipts = provider
            .list_canonical_tool_receipts("alice", "run-1")
            .await
            .unwrap();
        assert_eq!(
            receipts
                .iter()
                .map(|receipt| receipt.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call-1", "call-2"]
        );
        assert!(
            provider
                .list_canonical_tool_receipts("bob", "run-1")
                .await
                .unwrap()
                .is_empty()
        );

        let changed = canonical_receipt("alice", "run-1", 1, "call-1", "changed");
        assert!(
            provider
                .save_canonical_tool_receipt(&changed)
                .await
                .is_err()
        );
        assert_eq!(
            provider
                .list_canonical_tool_receipts("alice", "run-1")
                .await
                .unwrap(),
            receipts
        );
    }

    #[tokio::test]
    async fn sessions_round_trip_without_durable_storage() {
        let provider = InMemoryProvider::new();
        let session = crate::session::SessionStore::new().create_for_user("alice");
        provider.save_session(&session).await.unwrap();
        assert_eq!(
            provider
                .load_session("alice", session.id())
                .await
                .unwrap()
                .unwrap()
                .id(),
            session.id()
        );
        assert!(
            provider
                .load_session("bob", session.id())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn conversation_policy_round_trips_without_durable_storage() {
        let provider = InMemoryProvider::new();
        let record = ConversationPolicyRecord::new_for_user(
            "alice",
            "conversation-1",
            crate::uar::domain::policy::RunPolicy {
                memory_enabled: Some(false),
                ..crate::uar::domain::policy::RunPolicy::default()
            },
        );
        provider.save_conversation_policy(&record).await.unwrap();
        assert_eq!(
            provider
                .load_conversation_policy("alice", "conversation-1")
                .await
                .unwrap(),
            Some(record)
        );
        assert!(
            provider
                .load_conversation_policy("bob", "conversation-1")
                .await
                .unwrap()
                .is_none()
        );
        provider
            .delete_conversation_policy("bob", "conversation-1")
            .await
            .unwrap();
        assert!(
            provider
                .load_conversation_policy("alice", "conversation-1")
                .await
                .unwrap()
                .is_some()
        );
        provider
            .delete_conversation_policy("alice", "conversation-1")
            .await
            .unwrap();
        assert!(
            provider
                .load_conversation_policy("alice", "conversation-1")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn deleting_a_knowledge_base_removes_owned_rows() {
        let provider = InMemoryProvider::new();
        let kb = KnowledgeBase {
            id: "kb-1".into(),
            owner_id: "anonymous".into(),
            name: "test".into(),
            description: None,
            config: Default::default(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        provider.save_knowledge_base(&kb).await.unwrap();
        provider
            .delete_knowledge_base(&kb.owner_id, &kb.id)
            .await
            .unwrap();
        assert!(
            provider
                .get_knowledge_base(&kb.owner_id, &kb.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn knowledge_rows_are_partitioned_by_owner() {
        let provider = InMemoryProvider::new();
        let now = chrono::Utc::now().to_rfc3339();
        let kb = KnowledgeBase {
            id: "alice-kb".into(),
            owner_id: "v1:k:issuer:i:7:fixture:local:s:5:alice".into(),
            name: "private".into(),
            description: None,
            config: Default::default(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let document = KnowledgeDocument {
            id: "alice-doc".into(),
            owner_id: "v1:k:issuer:i:7:fixture:local:s:5:alice".into(),
            kb_id: kb.id.clone(),
            filename: "private.txt".into(),
            file_path: None,
            mime_type: Some("text/plain".into()),
            chunk_count: 1,
            status: DocumentStatus::Indexed,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let chunk = KnowledgeChunk {
            id: Uuid::new_v4(),
            owner_id: "v1:k:issuer:i:7:fixture:local:s:5:alice".into(),
            kb_id: kb.id.clone(),
            document_id: Some(document.id.clone()),
            content: "alice secret".into(),
            metadata: None,
            embedding: vec![1.0],
            created_at: now,
        };

        provider.save_knowledge_base(&kb).await.unwrap();
        provider.save_document(&document).await.unwrap();
        provider.save_chunk(&chunk).await.unwrap();

        assert!(
            provider
                .get_knowledge_base("v1:k:issuer:i:7:fixture:local:s:3:bob", &kb.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            provider
                .get_document("v1:k:issuer:i:7:fixture:local:s:3:bob", &document.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            provider
                .search_knowledge_scoped(
                    "v1:k:issuer:i:7:fixture:local:s:3:bob",
                    &[&kb.id],
                    &[1.0],
                    10,
                    0.0
                )
                .await
                .unwrap()
                .is_empty()
        );

        provider
            .delete_knowledge_base("v1:k:issuer:i:7:fixture:local:s:3:bob", &kb.id)
            .await
            .unwrap();
        assert!(
            provider
                .get_knowledge_base("v1:k:issuer:i:7:fixture:local:s:5:alice", &kb.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            provider
                .get_document("v1:k:issuer:i:7:fixture:local:s:5:alice", &document.id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn delete_session_cascades_and_is_scoped_to_owner() {
        let provider = InMemoryProvider::new();
        let alice =
            crate::uar::security::claims::CredentialPrincipal::for_test("alice").storage_key();
        let bob = crate::uar::security::claims::CredentialPrincipal::for_test("bob").storage_key();

        // Alice creates a session.
        let session = crate::session::SessionStore::new().create_for_user(&alice);
        let session_id = session.id().to_string();
        provider.save_session(&session).await.unwrap();

        // Alice also has a conversation policy for the same conversation ID.
        let record = ConversationPolicyRecord::new_for_user(
            &alice,
            &session_id,
            crate::uar::domain::policy::RunPolicy::default(),
        );
        assert!(
            provider
                .save_principal_conversation_policy(&record, None)
                .await
                .unwrap()
        );
        let foreign = ConversationPolicyRecord::new_for_user(
            &bob,
            &session_id,
            crate::uar::domain::policy::RunPolicy::default(),
        );
        assert!(
            provider
                .save_principal_conversation_policy(&foreign, None)
                .await
                .unwrap()
        );
        // Even an identical owner string in the legacy namespace is separate data.
        let legacy = record.clone();
        provider.save_conversation_policy(&legacy).await.unwrap();

        // Bob cannot delete Alice's session.
        assert!(!provider.delete_session(&bob, &session_id).await.unwrap());
        assert_eq!(
            provider
                .load_principal_conversation_policy(&alice, &session_id)
                .await
                .unwrap(),
            Some(record)
        );

        // Alice can delete her own session.
        assert!(provider.delete_session(&alice, &session_id).await.unwrap());

        // Session is gone.
        assert!(
            provider
                .load_session(&alice, &session_id)
                .await
                .unwrap()
                .is_none()
        );

        // Conversation policy cascaded.
        assert!(
            provider
                .load_principal_conversation_policy(&alice, &session_id)
                .await
                .unwrap()
                .is_none()
        );

        // Deleting again returns false (idempotent).
        assert!(!provider.delete_session(&alice, &session_id).await.unwrap());
        assert_eq!(
            provider
                .load_principal_conversation_policy(&bob, &session_id)
                .await
                .unwrap(),
            Some(foreign)
        );
        assert_eq!(
            provider
                .load_conversation_policy(&alice, &session_id)
                .await
                .unwrap(),
            Some(legacy)
        );
    }

    #[tokio::test]
    async fn list_expired_sessions_respects_cutoff() {
        let provider = InMemoryProvider::new();

        // Create a fresh session (last_activity is now).
        let session = crate::session::SessionStore::new().create_for_user("alice");
        provider.save_session(&session).await.unwrap();

        // A cutoff in the past should not match a just-created session.
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let expired = provider.list_expired_sessions(past).await.unwrap();
        assert!(expired.is_empty());

        // A cutoff in the future should match.
        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let expired = provider.list_expired_sessions(future).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, "alice");
        assert_eq!(expired[0].1, session.id());
    }
}
