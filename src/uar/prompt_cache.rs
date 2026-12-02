use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::uar::rag::authority::{KnowledgeAuthority, KnowledgeLineage};

/// Cached prompt metadata for Anthropic-compatible prompt caching.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedEntry {
    /// Number of input tokens represented by this cached block.
    pub token_count: u32,
    /// Opaque compiled representation of the block.
    pub compiled_representation: Vec<u8>,
    /// Creation timestamp in UTC.
    pub created_at: DateTime<Utc>,
}

impl std::fmt::Debug for CachedEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedEntry").field("token_count",&self.token_count)
            .field("compiled_bytes",&self.compiled_representation.len()).field("created_at",&self.created_at).finish()
    }
}

/// Abstract cache provider for prompt-caching backends.
#[async_trait]
pub trait PromptCacheProvider: std::fmt::Debug + Send + Sync {
    /// Lookup a cached entry by normalized content hash.
    async fn get(&self, hash: &str) -> Option<CachedEntry>;
    /// Store or overwrite a cached entry.
    async fn set(&self, hash: &str, entry: CachedEntry) -> Result<()>;
    /// Insert only on an actual miss. Backends without an atomic insert may decline.
    async fn insert_if_absent(&self, _hash: &str, _entry: CachedEntry) -> Result<Option<bool>> {
        Ok(None)
    }
    /// Delete one cached entry.
    async fn delete(&self, hash: &str) -> Result<()>;
    /// Clear all cached entries.
    async fn clear(&self) -> Result<()>;
}

/// The partition and authorization revision come from the admitted run host.
#[derive(Clone, Debug)]
pub(crate) struct PreparedPrefixCache {
    provider: Arc<dyn PromptCacheProvider>,
    partition: String,
    authority: String,
}

impl PreparedPrefixCache {
    pub(crate) fn new(provider: Arc<dyn PromptCacheProvider>, owner: &str, agent_revision: &str, authority: String) -> Self {
        Self { provider, partition: crate::uar::runtime::checkpoint::raw_digest(&(owner, agent_revision)), authority }
    }

    /// The decision travels with the exact prepared packet, including through ranking.
    pub(crate) async fn lookup(&self, profile: &crate::llm::DestinationRequestPreparation, connection: &str,
        fragments: &[crate::uar::runtime::prompt::PromptFragment],
        knowledge: Option<&crate::llm::orchestrator::ProviderKnowledge>) -> Result<(Option<String>, PrefixLookup)> {
        use crate::uar::runtime::checkpoint::raw_digest;
        use crate::uar::runtime::prompt::{Authority, PromptSection};
        let mut lookup = PrefixLookup {
            receipt: serde_json::json!({"mechanism":"host_compiled_system_prefix","template_sha256":raw_digest(&profile.template)}),
            fill: None,
        };
        let mut source = None;
        for fragment in fragments {
            if fragment.authority == Authority::Retrieved && source.is_none() && fragment.id == "retrieved.rag"
                && fragment.section == PromptSection::MemoryAndRetrieval
                && let Some(verified) = knowledge.and_then(|binding| binding.cache_source(fragment))
            {
                source = Some(verified);
                continue;
            }
            if matches!(fragment.authority, Authority::Retrieved | Authority::User | Authority::Skill)
                || matches!(fragment.section, PromptSection::ConversationHistory | PromptSection::CurrentInput)
            {
                lookup.receipt["decision"] = "bypass_unverified_lineage".into();
                return Ok((None, lookup));
            }
        }
        // A run with other protected derivatives cannot establish independent prefix lineage.
        if knowledge.is_some() && source.is_none() {
            lookup.receipt["decision"] = "bypass_unverified_lineage".into();
            return Ok((None, lookup));
        }
        let fields = &profile.request_profile;
        let contract = &profile.budget_contract;
        let key = raw_digest(&(
            "uar-host-system-prefix-v3", &self.partition, &self.authority, connection,
            (&fields.qualified_model, &fields.endpoint_fingerprint, &fields.endpoint_kind, &fields.wire_model, &fields.model_revision),
            (&fields.profile_id, &fields.profile_revision, &fields.settings_revision, &profile.template, &profile.exact_settings),
            (&contract.destination_model, format!("{:?}", contract.wire), format!("{:?}", contract.counting), format!("{:?}", contract.output_ceiling)),
            fragments, source.map(|(_, pins)| pins),
        ));
        let _lease = match source {
            Some((authority, pins)) => match authority.lease(pins).await {
                Ok(lease) => Some(lease),
                Err(blocked) => {
                    self.provider.delete(&key).await.ok();
                    return Err(blocked.into());
                }
            },
            None => None,
        };
        lookup.receipt["key_sha256"] = serde_json::json!(key);
        if let Some(entry) = self.provider.get(&key).await
            && let Ok((bound_key, digest, rendered)) = serde_json::from_slice::<(String,String,String)>(&entry.compiled_representation)
            && bound_key == key && rendered.len() <= 65_536 && digest == rendered_sha256(&rendered)
        {
            lookup.receipt["decision"] = "hit".into();
            lookup.receipt["entry_created_at"] = serde_json::json!(entry.created_at);
            lookup.receipt["prefix_tokens"] = entry.token_count.into();
            return Ok((Some(rendered), lookup));
        }
        lookup.receipt["decision"] = "miss".into();
        lookup.fill = Some(PrefixFillTarget {
            provider: self.provider.clone(), key, counting: contract.counting,
            source: source.map(|(authority, pins)| (authority.clone(), pins.clone())),
        });
        Ok((None, lookup))
    }
}

fn rendered_sha256(rendered: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(rendered.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) struct PrefixLookup {
    pub(crate) receipt: serde_json::Value,
    fill: Option<PrefixFillTarget>,
}

struct PrefixFillTarget {
    provider: Arc<dyn PromptCacheProvider>,
    key: String,
    counting: crate::uar::runtime::context::token_service::SerializedCountingContract,
    source: Option<(KnowledgeAuthority, KnowledgeLineage)>,
}

impl PrefixLookup {
    pub(crate) fn bind_rendered(&mut self, rendered: &str) -> Option<PendingPrefixFill> {
        use crate::uar::runtime::context::token_service::TokenService;
        let digest = rendered_sha256(rendered);
        self.receipt["rendered_prefix_sha256"] = serde_json::json!(digest);
        let target = self.fill.take()?;
        if rendered.is_empty() || rendered.len() > 65_536 { return None; }
        let token_count = u32::try_from(TokenService::count_serialized(target.counting, rendered.as_bytes()).ok()?.tokens).ok()?;
        let compiled_representation = serde_json::to_vec(&(&target.key, digest, rendered)).ok()?;
        Some(PendingPrefixFill { target, entry: CachedEntry { token_count, compiled_representation, created_at: Utc::now() } })
    }
}

pub(crate) struct PendingPrefixFill {
    target: PrefixFillTarget,
    entry: CachedEntry,
}

impl PendingPrefixFill {
    pub(crate) async fn store(self) -> &'static str {
        let target = self.target;
        let _lease = match &target.source {
            Some((authority, pins)) => match authority.lease(pins).await {
                Ok(lease) => Some(lease),
                Err(_) => {
                    target.provider.delete(&target.key).await.ok();
                    return crate::uar::rag::authority::KnowledgeBlocked::CODE;
                }
            },
            None => None,
        };
        match target.provider.insert_if_absent(&target.key, self.entry).await {
            Ok(Some(true)) => "created",
            Ok(Some(false)) => "already_present",
            _ => "unavailable",
        }
    }
}

/// In-memory prompt cache backed by a bounded, read/write-locked map.
///
/// Used as the default provider when no external cache backend is configured.
/// Suitable for development, testing, and single-process deployments where
/// cross-process cache sharing is not required.
#[derive(Clone)]
pub struct SurrealMemPromptCacheProvider {
    store: Arc<RwLock<HashMap<String, CachedEntry>>>,
}

impl std::fmt::Debug for SurrealMemPromptCacheProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SurrealMemPromptCacheProvider").finish_non_exhaustive()
    }
}

impl SurrealMemPromptCacheProvider {
    fn insert(store: &mut HashMap<String, CachedEntry>, hash: &str, entry: CachedEntry) {
        if store.len() >= 512 && !store.contains_key(hash)
            && let Some(oldest) = store.iter().min_by_key(|(_, value)| value.created_at).map(|(key, _)| key.clone()) {
            store.remove(&oldest);
        }
        store.insert(hash.to_owned(), entry);
    }

    /// Create a new empty in-memory prompt cache.
    pub async fn new() -> Result<Self> {
        Ok(Self {
            store: Arc::new(RwLock::new(HashMap::new())),
        })
    }
}

#[async_trait]
impl PromptCacheProvider for SurrealMemPromptCacheProvider {
    async fn get(&self, hash: &str) -> Option<CachedEntry> {
        self.store.read().await.get(hash).cloned()
    }

    async fn set(&self, hash: &str, entry: CachedEntry) -> Result<()> {
        let mut store = self.store.write().await;
        Self::insert(&mut store, hash, entry);
        Ok(())
    }

    async fn insert_if_absent(&self, hash: &str, entry: CachedEntry) -> Result<Option<bool>> {
        let mut store = self.store.write().await;
        if store.contains_key(hash) { return Ok(Some(false)); }
        Self::insert(&mut store, hash, entry);
        Ok(Some(true))
    }

    async fn delete(&self, hash: &str) -> Result<()> {
        self.store.write().await.remove(hash);
        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        self.store.write().await.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn surreal_mem_cache_round_trip() {
        let cache = SurrealMemPromptCacheProvider::new()
            .await
            .expect("cache should initialize");
        let entry = CachedEntry {
            token_count: 42,
            compiled_representation: b"compiled".to_vec(),
            created_at: Utc::now(),
        };

        cache
            .set("abc123", entry.clone())
            .await
            .expect("set should succeed");
        let fetched = cache.get("abc123").await.expect("entry should exist");

        assert_eq!(fetched.token_count, entry.token_count);
        assert_eq!(
            fetched.compiled_representation,
            entry.compiled_representation
        );
    }

    #[tokio::test]
    async fn surreal_mem_cache_delete_and_clear() {
        let cache = SurrealMemPromptCacheProvider::new()
            .await
            .expect("cache should initialize");

        cache
            .set(
                "one",
                CachedEntry {
                    token_count: 1,
                    compiled_representation: vec![1],
                    created_at: Utc::now(),
                },
            )
            .await
            .expect("set should succeed");
        cache
            .set(
                "two",
                CachedEntry {
                    token_count: 2,
                    compiled_representation: vec![2],
                    created_at: Utc::now(),
                },
            )
            .await
            .expect("set should succeed");

        cache.delete("one").await.expect("delete should succeed");
        assert!(cache.get("one").await.is_none());
        assert!(cache.get("two").await.is_some());

        cache.clear().await.expect("clear should succeed");
        assert!(cache.get("two").await.is_none());
    }
}
