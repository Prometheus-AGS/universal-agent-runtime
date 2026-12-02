//! Current host authority for private, retrieved knowledge and anything derived from it.
//! A release reads the process-local catalog fence before the owner fence. Peer datastore
//! writers and embedding-backend reloads are observed by the live read, outside these fences.

use std::{collections::{BTreeSet, HashMap}, sync::{Arc, LazyLock, Mutex, Weak}};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::uar::{
    domain::{
        agent_store::resolve_registered_agent,
        artifact::AgentArtifact,
        knowledge::{DocumentStatus, EmbeddingFingerprint, KnowledgeBase, KnowledgeChunk, KnowledgeMatch},
        policy::{PolicyResolutionInput, PolicyUniverse, RunPolicy, load_owner_scoped_conversation_policy,
            policy_from_agent_artifact, resolve_run_policy},
    },
    persistence::{PersistenceLayer, ingestion_records::{IngestionJob, IngestionState, SourceFreshness},
        knowledge_namespace::KnowledgeNamespace},
    rag::verification::claims::ClaimSource,
    runtime::{actor::messages::ActorOwner, checkpoint::raw_digest, matching::VectorMatcher,
        skills::current_authority::CurrentSkillAuthority},
    settings::manager::SettingsManager,
};

/// No storage error, source identifier, snippet, or ownership distinction is public.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("Required knowledge evidence is unavailable")]
pub(crate) struct KnowledgeBlocked;

impl KnowledgeBlocked {
    pub(crate) const CODE: &'static str = "knowledge_evidence_blocked";
}

type Fence = tokio::sync::RwLock<()>;
static FENCES: LazyLock<Mutex<HashMap<String, Weak<Fence>>>> = LazyLock::new(Mutex::default);
static CATALOG: Fence = Fence::const_new(());

pub(crate) async fn knowledge_catalog_mutation() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    CATALOG.write().await
}

pub(crate) async fn knowledge_setting_mutation(key: &str) -> Option<tokio::sync::RwLockWriteGuard<'static, ()>> {
    if key == "run_policy.global" { Some(knowledge_catalog_mutation().await) } else { None }
}

fn owner_fence(owner: &str) -> Arc<Fence> {
    let mut entries = FENCES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(fence) = entries.get(owner).and_then(Weak::upgrade) { return fence; }
    entries.retain(|_, fence| fence.strong_count() != 0);
    let fence = Arc::new(Fence::new(()));
    entries.insert(owner.to_owned(), Arc::downgrade(&fence));
    fence
}

/// Held by the concrete store until a source or owner policy mutation commits.
pub(crate) async fn knowledge_mutation(owner: &str) -> tokio::sync::OwnedRwLockWriteGuard<()> {
    owner_fence(owner).write_owned().await
}

/// Keep alive through the bounded local handoff. Never hold across an entire streamed response.
pub(crate) struct KnowledgeLease {
    _guard: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    _catalog: Option<tokio::sync::RwLockReadGuard<'static, ()>>,
}

impl KnowledgeLease {
    async fn acquire(owner: &str) -> Self {
        let catalog = CATALOG.read().await;
        let owner = owner_fence(owner).read_owned().await;
        Self { _guard: Some(owner), _catalog: Some(catalog) }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct KnowledgeSource {
    owner: String,
    kb_id: String,
    kb_created_at: String,
    indexed_embedding: Option<EmbeddingFingerprint>,
    kb_generation: Option<String>,
    retrieval_space: EmbeddingFingerprint,
    document_id: Option<String>,
    document_revision: Option<String>,
    ingestion_generation: Option<String>,
    #[serde(default, skip_serializing_if = "SourceFreshness::is_current")]
    source_freshness: SourceFreshness,
    chunk_id: Uuid,
    chunk_revision: String,
    content_sha256: String,
}

/// Protected, content-free stamps. Deserialize only from host-owned records.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct KnowledgeLineage {
    sources: Vec<KnowledgeSource>,
}

impl std::fmt::Debug for KnowledgeLineage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KnowledgeLineage").field("source_count", &self.sources.len()).finish()
    }
}

impl KnowledgeLineage {
    pub(crate) fn is_empty(&self) -> bool { self.sources.is_empty() }

    pub(crate) fn is_superseded(&self, chunk_id: Uuid) -> bool {
        self.sources.iter().any(|pin| pin.chunk_id == chunk_id && !pin.source_freshness.is_current())
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        for pin in &other.sources {
            if !self.sources.contains(pin) {
                self.sources.push(pin.clone());
            }
        }
    }
}

/// Constructed from the same trusted owner and policy scope used for other host admissions.
#[derive(Clone)]
pub(crate) struct KnowledgeAuthority {
    store: Option<Arc<dyn PersistenceLayer>>,
    settings: Option<Arc<SettingsManager>>,
    owner: Option<ActorOwner>,
    owner_id: String,
    conversation: String,
    artifact: AgentArtifact,
    registered: bool,
    ceiling: Vec<String>,
    matcher: Arc<VectorMatcher>,
    read_timeout: std::time::Duration,
}

impl std::fmt::Debug for KnowledgeAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KnowledgeAuthority").finish_non_exhaustive()
    }
}

impl KnowledgeAuthority {
    pub(crate) fn new(policy: CurrentSkillAuthority, matcher: Arc<VectorMatcher>, read_timeout: std::time::Duration) -> Self {
        Self {
            store: policy.persistence, settings: policy.settings, owner: policy.owner,
            owner_id: policy.owner_id, conversation: policy.conversation_id,
            artifact: policy.artifact, registered: policy.require_registered,
            ceiling: policy.ceiling.knowledge_bases.ids, matcher, read_timeout,
        }
    }

    /// Bind only physical matches returned by this run's owner-scoped retrieval.
    pub(crate) async fn capture(
        &self, matches: &[KnowledgeMatch], searched_kbs: &[String], space: &EmbeddingFingerprint,
    ) -> Result<(KnowledgeLineage, HashMap<String, String>), KnowledgeBlocked> {
        if matches.is_empty() { return Ok(Default::default()); }
        tokio::time::timeout(self.read_timeout, self.capture_current(matches, searched_kbs, space))
            .await.map_err(|_| KnowledgeBlocked)?
    }

    async fn capture_current(
        &self, matches: &[KnowledgeMatch], searched_kbs: &[String], space: &EmbeddingFingerprint,
    ) -> Result<(KnowledgeLineage, HashMap<String, String>), KnowledgeBlocked> {
        let _lease = KnowledgeLease::acquire(&self.owner_id).await;
        let current = self.current().await.map_err(|_| KnowledgeBlocked)?;
        let mut pins = KnowledgeLineage::default();
        let mut names = HashMap::new();
        for hit in matches {
            let chunk = &hit.chunk;
            if chunk.owner_id != self.owner_id || !searched_kbs.contains(&chunk.kb_id) {
                return Err(KnowledgeBlocked);
            }
            let (pin, name, _) = self.point(&current, &chunk.kb_id, chunk.id, space).await.map_err(|_| KnowledgeBlocked)?;
            if pin.document_id != chunk.document_id || pin.chunk_revision != chunk_revision(chunk)
                || pin.content_sha256 != content_digest(&chunk.content) {
                return Err(KnowledgeBlocked);
            }
            if let (Some(id), Some(name)) = (&pin.document_id, name) {
                names.insert(id.clone(), name);
            }
            pins.sources.push(pin);
        }
        Ok((pins, names))
    }

    pub(crate) async fn check(&self, lineage: &KnowledgeLineage) -> Result<(), KnowledgeBlocked> {
        if lineage.is_empty() { return Ok(()); }
        tokio::time::timeout(self.read_timeout, self.check_current(lineage)).await.map_err(|_| KnowledgeBlocked)?
    }

    async fn check_current(&self, lineage: &KnowledgeLineage) -> Result<(), KnowledgeBlocked> {
        let current = self.current().await.map_err(|_| KnowledgeBlocked)?;
        for pin in &lineage.sources {
            self.checked_content(&current, pin).await?;
        }
        Ok(())
    }

    async fn checked_content(&self, current: &CurrentPolicy, pin: &KnowledgeSource) -> Result<String, KnowledgeBlocked> {
        if pin.owner != self.owner_id { return Err(KnowledgeBlocked); }
        let (actual, _, content) = self.point(current, &pin.kb_id, pin.chunk_id, &pin.retrieval_space)
            .await.map_err(|_| KnowledgeBlocked)?;
        if actual != *pin { return Err(KnowledgeBlocked); }
        Ok(content)
    }

    /// Re-read the exact protected candidates for host claim adjudication.
    pub(crate) async fn claim_sources(&self, lineage: &KnowledgeLineage)
        -> Result<(KnowledgeLease, Vec<ClaimSource>), KnowledgeBlocked> {
        if lineage.is_empty() { return Ok((self.lease(lineage).await?, Vec::new())); }
        tokio::time::timeout(self.read_timeout, async {
            let lease = KnowledgeLease::acquire(&self.owner_id).await;
            let current = self.current().await.map_err(|_| KnowledgeBlocked)?;
            let mut sources = Vec::with_capacity(lineage.sources.len());
            for (index, pin) in lineage.sources.iter().enumerate() {
                let content = self.checked_content(&current, pin).await?;
                let source_version = if pin.ingestion_generation.is_some() {
                    IngestionJob::SOURCE_REVISION.to_string()
                } else {
                    raw_digest(&(&pin.document_revision, &pin.chunk_revision, &pin.content_sha256))
                };
                sources.push(ClaimSource {
                    marker: index + 1, chunk_id: pin.chunk_id.to_string(), knowledge_base_id: pin.kb_id.clone(),
                    document_id: pin.document_id.clone(), source_version, content,
                    superseded: !pin.source_freshness.is_current(),
                });
            }
            Ok((lease, sources))
        }).await.map_err(|_| KnowledgeBlocked)?
    }

    pub(crate) async fn lease(&self, lineage: &KnowledgeLineage) -> Result<KnowledgeLease, KnowledgeBlocked> {
        if lineage.is_empty() { return Ok(KnowledgeLease { _guard: None, _catalog: None }); }
        tokio::time::timeout(self.read_timeout, async {
            let lease = KnowledgeLease::acquire(&self.owner_id).await;
            self.check_current(lineage).await?;
            Ok(lease)
        }).await.map_err(|_| KnowledgeBlocked)?
    }

    async fn current(&self) -> anyhow::Result<CurrentPolicy> {
        let db = self.store.as_deref().ok_or(KnowledgeBlocked)?;
        let subject = match &self.owner {
            Some(owner) => {
                anyhow::ensure!(owner.session_owner_key()? == self.owner_id, KnowledgeBlocked);
                owner.user_id()
            }
            None => {
                anyhow::ensure!(self.owner_id == crate::session::ANONYMOUS_SESSION_OWNER, KnowledgeBlocked);
                crate::session::ANONYMOUS_SESSION_OWNER
            }
        };
        let agent = if self.registered {
            let live = resolve_registered_agent(Some(db), &self.artifact.id).await?;
            anyhow::ensure!(live.id == self.artifact.id && live.definition_revision() == self.artifact.definition_revision()
                && self.artifact.catalog_metadata().is_none_or(|old| live.catalog_metadata()
                    .is_some_and(|new| old.source == new.source && old.revision == new.revision)), KnowledgeBlocked);
            policy_from_agent_artifact(&live)
        } else {
            policy_from_agent_artifact(&self.artifact)
        };
        let global = match &self.settings {
            Some(manager) => manager.get_typed_for_admission::<RunPolicy>("run_policy.global").await?,
            None => None,
        };
        let (conversation, _) = load_owner_scoped_conversation_policy(db, subject, &self.conversation, self.owner.as_ref()).await?;
        Ok(CurrentPolicy { global, agent, conversation })
    }

    async fn point(&self, policy: &CurrentPolicy, kb_id: &str, chunk_id: Uuid, space: &EmbeddingFingerprint)
        -> anyhow::Result<(KnowledgeSource, Option<String>, String)> {
        let db = self.store.as_deref().ok_or(KnowledgeBlocked)?;
        let kb = db.get_knowledge_base(&self.owner_id, kb_id).await?.ok_or(KnowledgeBlocked)?;
        anyhow::ensure!(kb.id == kb_id && kb.owner_id == self.owner_id && !kb.regeneration_unavailable()
            && self.matcher.pin_embedding().fingerprint() == *space, KnowledgeBlocked);
        kb.ensure_embedding_space(space)?;
        // An id shadows a name in the actual retrieval resolver. Never grant on a shadowed name.
        let name_resolves = kb.name == kb.id || (!kb.name.is_empty()
            && db.get_knowledge_base(&self.owner_id, &kb.name).await?.is_none()
            && db.get_knowledge_base_by_name(&self.owner_id, &kb.name).await?
                .is_some_and(|found| found.id == kb.id && found.owner_id == self.owner_id));
        anyhow::ensure!(self.ceiling.iter().any(|id| id == &kb.id || (name_resolves && id == &kb.name))
            && policy.permits(&kb, name_resolves), KnowledgeBlocked);

        let chunk = db.get_knowledge_chunk(&self.owner_id, chunk_id).await?.ok_or(KnowledgeBlocked)?;
        anyhow::ensure!(chunk.id == chunk_id && chunk.kb_id == kb.id && chunk.owner_id == self.owner_id
            && !chunk.created_at.is_empty(), KnowledgeBlocked);
        if let Some(recorded) = chunk.metadata.as_ref().and_then(|m| m.get("embedding_space")) {
            anyhow::ensure!(serde_json::from_value::<EmbeddingFingerprint>(recorded.clone())? == *space, KnowledgeBlocked);
        }
        let mut document_revision = None;
        let mut ingestion_generation = None;
        let mut source_freshness = SourceFreshness::Current;
        let mut name = None;
        if let Some(id) = &chunk.document_id {
            let doc = db.get_document(&self.owner_id, id).await?.ok_or(KnowledgeBlocked)?;
            anyhow::ensure!(doc.id == *id && doc.kb_id == kb.id && doc.owner_id == self.owner_id
                && doc.status == DocumentStatus::Indexed && !doc.updated_at.is_empty(), KnowledgeBlocked);
            document_revision = Some(raw_digest(&doc));
            name = Some(doc.filename);
            if db.supports_durable_ingestion()
                && let Some(job) = db.get_ingestion_job(&self.owner_id, id).await? {
                job.validate_namespace()?;
                anyhow::ensure!(job.owner_id == self.owner_id && job.document_id == *id && job.kb_id == kb.id
                    && job.state == IngestionState::Indexed && !job.generation.is_empty(), KnowledgeBlocked);
                source_freshness = job.source_freshness;
                ingestion_generation = Some(job.generation);
            }
        } else {
            // Basic filesystem ingest intentionally has chunk-only records in the anonymous namespace.
            anyhow::ensure!(KnowledgeNamespace::for_owner(&self.owner_id)?.is_legacy(), KnowledgeBlocked);
        }
        Ok((KnowledgeSource {
            owner: self.owner_id.clone(), kb_id: kb.id, kb_created_at: kb.created_at,
            indexed_embedding: kb.config.indexed_embedding, kb_generation: kb.config.regeneration.map(|job| job.generation),
            retrieval_space: space.clone(), document_id: chunk.document_id.clone(), document_revision,
            ingestion_generation, source_freshness, chunk_id, chunk_revision: chunk_revision(&chunk), content_sha256: content_digest(&chunk.content),
        }, name, chunk.content))
    }
}

struct CurrentPolicy {
    global: Option<RunPolicy>,
    agent: RunPolicy,
    conversation: Option<RunPolicy>,
}

impl CurrentPolicy {
    fn permits(&self, kb: &KnowledgeBase, name_resolves: bool) -> bool {
        // Resolve id and name to one physical resource before applying scope denies.
        let canonicalize = |mut policy: RunPolicy| {
            if name_resolves {
                for id in policy.knowledge_bases.ids.iter_mut().chain(&mut policy.knowledge_bases.denied_ids) {
                    if *id == kb.name { id.clone_from(&kb.id); }
                }
            }
            policy
        };
        let effective = resolve_run_policy(PolicyResolutionInput {
            global: self.global.clone().map(&canonicalize), agent: Some(canonicalize(self.agent.clone())),
            conversation: self.conversation.clone().map(canonicalize),
            universe: PolicyUniverse { knowledge_bases: BTreeSet::from([kb.id.clone()]), ..PolicyUniverse::default() },
            ..PolicyResolutionInput::default()
        });
        effective.knowledge_bases.ids.contains(&kb.id)
    }
}

fn chunk_revision(chunk: &KnowledgeChunk) -> String {
    raw_digest(&(&chunk.created_at, &chunk.metadata))
}

fn content_digest(content: &str) -> String {
    Sha256::digest(content.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}
