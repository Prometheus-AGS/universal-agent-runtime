//! Hybrid Retriever with Reciprocal Rank Fusion (RRF)
//!
//! Combines vector search results with graph traversal results
//! using RRF for optimal ranking.

use crate::uar::domain::{
    graph::{Citation, RAGContext},
    knowledge::{KnowledgeChunk, KnowledgeMatch},
};
use crate::uar::{
    domain::knowledge::{DocumentStatus, EmbeddingFingerprint},
    persistence::{PersistenceLayer, ingestion_records::{IngestionJob, IngestionState}},
};
use super::authority::KnowledgeBlocked;
use std::collections::HashMap;
use uuid::Uuid;

/// Follow the previous and next positions in the durable ingestion sequence.
/// Older uploads without the generation-bound position keep ordinary vector retrieval.
pub(crate) async fn document_neighbors(
    store: &dyn PersistenceLayer, owner: &str, selected_kbs: &[String], space: &EmbeddingFingerprint,
    seed: &KnowledgeChunk, query: &[f32], min_score: f32,
) -> anyhow::Result<Vec<KnowledgeMatch>> {
    if !store.supports_durable_ingestion() { return Ok(Vec::new()); }
    let Some(meta) = &seed.metadata else { return Ok(Vec::new()) };
    if meta.get("ingestion_generation").is_none() { return Ok(Vec::new()); }
    let document = seed.document_id.as_deref().ok_or(KnowledgeBlocked)?;
    let index = meta["index"].as_u64().ok_or(KnowledgeBlocked)?;
    anyhow::ensure!(seed.owner_id == owner && selected_kbs.contains(&seed.kb_id), KnowledgeBlocked);
    let job = store.get_ingestion_job(owner, document).await?.ok_or(KnowledgeBlocked)?;
    job.validate_namespace()?;
    let recorded_space = serde_json::to_value(space)?;
    anyhow::ensure!(job.owner_id == owner && job.document_id == document && job.kb_id == seed.kb_id
        && job.state == IngestionState::Indexed && !job.generation.is_empty()
        && position_matches(seed, &job, index, &recorded_space), KnowledgeBlocked);
    if !job.source_freshness.is_current() { return Ok(Vec::new()); }
    let kb = store.get_knowledge_base(owner, &seed.kb_id).await?.ok_or(KnowledgeBlocked)?;
    let doc = store.get_document(owner, document).await?.ok_or(KnowledgeBlocked)?;
    anyhow::ensure!(kb.owner_id == owner && kb.id == seed.kb_id && !kb.regeneration_unavailable()
        && kb.config.indexed_embedding.as_ref() == Some(space)
        && doc.owner_id == owner && doc.id == document && doc.kb_id == kb.id
        && doc.status == DocumentStatus::Indexed && index < doc.chunk_count as u64, KnowledgeBlocked);
    let mut adjacent = Vec::with_capacity(2);
    for position in [index.checked_sub(1), index.checked_add(1)].into_iter().flatten()
        .filter(|position| *position < doc.chunk_count as u64) {
        let hit = store.score_knowledge_chunk(owner, job.chunk_id(position), query).await?.ok_or(KnowledgeBlocked)?;
        anyhow::ensure!(position_matches(&hit.chunk, &job, position, &recorded_space), KnowledgeBlocked);
        if hit.score.is_finite() && hit.score >= min_score { adjacent.push(hit); }
    }
    // Point reads can straddle regeneration or withdrawal on another host.
    let after = store.get_knowledge_base(owner, &kb.id).await?.ok_or(KnowledgeBlocked)?;
    anyhow::ensure!(after.owner_id == owner && after.id == kb.id && after.created_at == kb.created_at
        && after.config.indexed_embedding == kb.config.indexed_embedding && after.config.regeneration == kb.config.regeneration
        && store.get_ingestion_job(owner, document).await?.as_ref() == Some(&job)
        && store.get_document(owner, document).await?.is_some_and(|current| current.owner_id == owner
            && current.kb_id == kb.id && current.id == doc.id && current.status == doc.status
            && current.updated_at == doc.updated_at && current.chunk_count == doc.chunk_count), KnowledgeBlocked);
    adjacent.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.chunk.id.cmp(&b.chunk.id)));
    Ok(adjacent)
}

fn position_matches(chunk: &KnowledgeChunk, job: &IngestionJob, position: u64, space: &serde_json::Value) -> bool {
    chunk.id == job.chunk_id(position) && chunk.owner_id == job.owner_id && chunk.kb_id == job.kb_id
        && chunk.document_id.as_deref() == Some(job.document_id.as_str())
        && chunk.metadata.as_ref().is_some_and(|meta| meta["index"].as_u64() == Some(position)
            && meta["ingestion_generation"].as_str() == Some(job.generation.as_str())
            && meta["embedding_space"] == *space
            && meta["knowledge_regeneration"].as_str() == job.regeneration.as_deref())
}

#[derive(Default)]
pub(crate) struct RankedKnowledge {
    pub matches: Vec<KnowledgeMatch>,
    pub adjacency: Vec<DocumentRank>,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct DocumentRank {
    pub chunk_id: Uuid,
    vector_rank: Option<usize>,
    graph_rank: Option<usize>,
    pub seed_chunk_id: Option<Uuid>,
    fused_rank: usize,
}

pub(crate) fn rank_document_neighbors(
    vector: Vec<KnowledgeMatch>, mut neighbors: Vec<KnowledgeMatch>, limit: usize,
) -> RankedKnowledge {
    let Some(seed_id) = vector.first().map(|m| m.chunk.id) else { return RankedKnowledge::default() };
    if neighbors.is_empty() || limit < 2 {
        return RankedKnowledge { matches: vector, adjacency: Vec::new() };
    }
    let original: HashMap<_, _> = vector.iter().enumerate().map(|(rank, m)| (m.chunk.id, (rank + 1, m.score))).collect();
    let outside = neighbors.iter().find(|m| !original.contains_key(&m.chunk.id)).map(|m| m.chunk.id);
    neighbors.retain(|m| original.contains_key(&m.chunk.id) || Some(m.chunk.id) == outside);
    let graph_scores: HashMap<_, _> = neighbors.iter().map(|m| (m.chunk.id, m.score)).collect();
    // Fuse full lane ranks. Reserve one final place by displacing the lowest
    // vector-only non-seed after scoring when a structural hit missed the full pool.
    let displaced = (vector.len() == limit && outside.is_some()).then(|| vector.iter().rev()
        .find(|m| m.chunk.id != seed_id && !graph_scores.contains_key(&m.chunk.id)).map(|m| m.chunk.id)).flatten();
    let fused = HybridRetriever::with_config(HybridRetrieverConfig {
        max_results: limit.saturating_add(neighbors.len()), ..Default::default()
    })
        .fuse(vector, neighbors);
    let mut ranked = RankedKnowledge::default();
    for (index, hit) in fused.into_iter().filter(|hit| Some(hit.chunk.id) != displaced).take(limit).enumerate() {
        let id = hit.chunk.id;
        let vector = original.get(&id);
        let score = vector.map(|entry| entry.1).unwrap_or_else(|| graph_scores[&id]);
        ranked.adjacency.push(DocumentRank { chunk_id: id, vector_rank: vector.map(|entry| entry.0),
            graph_rank: hit.graph_rank.map(|rank| rank + 1), seed_chunk_id: hit.graph_rank.map(|_| seed_id),
            fused_rank: index + 1 });
        ranked.matches.push(KnowledgeMatch { chunk: hit.chunk, score });
    }
    ranked
}

// =============================================================================
// Configuration
// =============================================================================

/// Configuration for hybrid retrieval.
#[derive(Debug, Clone)]
pub struct HybridRetrieverConfig {
    /// Weight for vector search results (0.0 to 1.0)
    pub vector_weight: f32,
    /// Weight for graph results (0.0 to 1.0)
    pub graph_weight: f32,
    /// RRF constant k (typically 60)
    pub rrf_k: f32,
    /// Maximum results to return
    pub max_results: usize,
    /// Minimum score threshold
    pub min_score: f32,
}

impl Default for HybridRetrieverConfig {
    fn default() -> Self {
        Self {
            vector_weight: 0.7,
            graph_weight: 0.3,
            rrf_k: 60.0,
            max_results: 10,
            min_score: 0.0,
        }
    }
}

// =============================================================================
// Retrieval Source
// =============================================================================

/// Source of a retrieved chunk.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RetrievalSource {
    Vector,
    Graph,
    Both,
}

/// A scored chunk with source attribution.
#[derive(Debug, Clone)]
pub struct ScoredChunk {
    pub chunk: KnowledgeChunk,
    pub score: f32,
    pub vector_rank: Option<usize>,
    pub graph_rank: Option<usize>,
    pub source: RetrievalSource,
}

// =============================================================================
// Hybrid Retriever
// =============================================================================

/// Combines vector and graph retrieval with RRF.
#[derive(Debug, Clone)]
pub struct HybridRetriever {
    config: HybridRetrieverConfig,
}

impl HybridRetriever {
    /// Create a new hybrid retriever with default config.
    pub fn new() -> Self {
        Self {
            config: HybridRetrieverConfig::default(),
        }
    }

    /// Create with custom configuration.
    pub fn with_config(config: HybridRetrieverConfig) -> Self {
        Self { config }
    }

    /// Combine vector search results with graph results using RRF.
    ///
    /// # Arguments
    /// * `vector_results` - Results from vector similarity search
    /// * `graph_results` - Results from graph traversal
    ///
    /// # Returns
    /// Combined and re-ranked results
    pub fn fuse(
        &self,
        vector_results: Vec<KnowledgeMatch>,
        graph_results: Vec<KnowledgeMatch>,
    ) -> Vec<ScoredChunk> {
        let mut chunk_scores: HashMap<String, ScoredChunk> = HashMap::new();

        // Process vector results
        for (rank, m) in vector_results.into_iter().enumerate() {
            let chunk_id = m.chunk.id.to_string();
            let rrf_score = self.rrf_score(rank, self.config.vector_weight);

            chunk_scores.insert(
                chunk_id,
                ScoredChunk {
                    chunk: m.chunk,
                    score: rrf_score,
                    vector_rank: Some(rank),
                    graph_rank: None,
                    source: RetrievalSource::Vector,
                },
            );
        }

        // Process graph results and combine
        for (rank, m) in graph_results.into_iter().enumerate() {
            let chunk_id = m.chunk.id.to_string();
            let rrf_score = self.rrf_score(rank, self.config.graph_weight);

            if let Some(existing) = chunk_scores.get_mut(&chunk_id) {
                // Found in both sources
                existing.score += rrf_score;
                existing.graph_rank = Some(rank);
                existing.source = RetrievalSource::Both;
            } else {
                chunk_scores.insert(
                    chunk_id,
                    ScoredChunk {
                        chunk: m.chunk,
                        score: rrf_score,
                        vector_rank: None,
                        graph_rank: Some(rank),
                        source: RetrievalSource::Graph,
                    },
                );
            }
        }

        // Sort by combined score
        let mut results: Vec<ScoredChunk> = chunk_scores
            .into_values()
            .filter(|c| c.score >= self.config.min_score)
            .collect();

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        results.truncate(self.config.max_results);

        tracing::debug!("RRF fusion: {} chunks from vector + graph", results.len());

        results
    }

    /// Calculate RRF score for a result at a given rank.
    #[allow(clippy::cast_precision_loss)]
    fn rrf_score(&self, rank: usize, weight: f32) -> f32 {
        weight / (self.config.rrf_k + rank as f32 + 1.0)
    }

    /// Build RAG context from fused results with citations.
    pub fn build_context(
        results: Vec<ScoredChunk>,
        document_names: &HashMap<String, String>,
    ) -> RAGContext {
        let mut context = RAGContext::default();

        for scored in results {
            // Add chunk
            context.chunks.push(scored.chunk.clone());

            // Build citation
            let doc_name = scored
                .chunk
                .document_id
                .as_ref()
                .and_then(|did| document_names.get(did))
                .cloned()
                .unwrap_or_else(|| "Unknown".to_string());

            let citation = Citation {
                chunk_id: scored.chunk.id.to_string(),
                document_id: scored.chunk.document_id.clone(),
                document_name: doc_name,
                relevance_score: scored.score,
                snippet: scored.chunk.content.chars().take(200).collect(),
                entities_mentioned: Vec::new(), // Would be populated by entity extractor
            };

            context.citations.push(citation);
        }

        context
    }
}

impl Default for HybridRetriever {
    fn default() -> Self {
        Self::new()
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use uuid::Uuid;

    fn make_chunk(id: &str, content: &str) -> KnowledgeChunk {
        KnowledgeChunk {
            id: Uuid::new_v4(),
            owner_id: "anonymous".to_string(),
            kb_id: "test-kb".to_string(),
            document_id: Some(id.to_string()),
            content: content.to_string(),
            metadata: None,
            embedding: Vec::new(),
            created_at: "2024-01-01".to_string(),
        }
    }

    fn arb_knowledge_match() -> impl Strategy<Value = KnowledgeMatch> {
        (
            "[a-zA-Z0-9_-]{1,32}",
            "[a-zA-Z0-9 ]{0,200}",
            prop::sample::select(&["2024-01-01", "2024-06-01", "2025-01-01"]),
            0.0f32..1.0f32,
        )
            .prop_map(|(doc_id, content, created_at, score)| KnowledgeMatch {
                chunk: KnowledgeChunk {
                    id: Uuid::new_v4(),
                    owner_id: "anonymous".to_string(),
                    kb_id: "test-kb".to_string(),
                    document_id: Some(doc_id),
                    content,
                    metadata: None,
                    embedding: Vec::new(),
                    created_at: created_at.to_string(),
                },
                score,
            })
    }

    #[test]
    fn test_rrf_fusion_empty() {
        let retriever = HybridRetriever::new();
        let results = retriever.fuse(vec![], vec![]);
        assert!(results.is_empty());
    }

    #[test]
    fn test_rrf_fusion_vector_only() {
        let retriever = HybridRetriever::new();
        let vector_results = vec![KnowledgeMatch {
            chunk: make_chunk("doc1", "Test content"),
            score: 0.9,
        }];

        let results = retriever.fuse(vector_results, vec![]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, RetrievalSource::Vector);
    }

    #[test]
    fn test_rrf_fusion_both_sources() {
        let retriever = HybridRetriever::new();
        let chunk = make_chunk("doc1", "Test content");

        let vector_results = vec![KnowledgeMatch {
            chunk: chunk.clone(),
            score: 0.9,
        }];
        let graph_results = vec![KnowledgeMatch {
            chunk: chunk.clone(),
            score: 0.8,
        }];

        let results = retriever.fuse(vector_results, graph_results);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, RetrievalSource::Both);
        // Score should be sum of both RRF scores
        assert!(results[0].score > 0.0);
    }

    proptest! {
        #[test]
        fn rrf_scores_are_bounded_and_sorted(
            vector_results in prop::collection::vec(arb_knowledge_match(), 0..20),
            graph_results in prop::collection::vec(arb_knowledge_match(), 0..20),
        ) {
            let retriever = HybridRetriever::new();
            let results = retriever.fuse(vector_results, graph_results);

            assert!(results.len() <= retriever.config.max_results);

            for scored in &results {
                assert!(scored.score >= 0.0);
                assert!(scored.score <= 1.1); // weights <= 1.0, k = 60, so score <= 1.0
            }

            for i in 1..results.len() {
                assert!(
                    results[i - 1].score >= results[i].score,
                    "RRF results must be sorted descending"
                );
            }
        }

        #[test]
        fn rrf_empty_inputs_yield_empty_output(
            vector_results in prop::collection::vec(arb_knowledge_match(), 0..=0),
            graph_results in prop::collection::vec(arb_knowledge_match(), 0..=0),
        ) {
            let retriever = HybridRetriever::new();
            let results = retriever.fuse(vector_results, graph_results);
            assert!(results.is_empty());
        }
    }
}
