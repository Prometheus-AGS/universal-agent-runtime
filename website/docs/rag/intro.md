# How chat selects and cites evidence

Attach an indexed knowledge base to a conversation and ask a question whose
answer depends on a particular passage. Two observations matter. First, did
retrieval find the right passage? Second, does the passage support the claim
the model actually made? RC.7 records these observations separately in the run.
For instructions on creating a knowledge base and attaching it to a conversation,
see [Use knowledge](../knowledge/overview.md).

## How a neighboring passage can enter the answer

Direct knowledge search ranks chunks by vector similarity. In chat, the
highest-ranked chunk can also point to the immediately preceding and following
positions in its document. UAR scores those passages with the original query
embedding. A neighbor must meet the minimum score and belong to the selected
owner, document, ingestion generation and embedding space. This lets an
exception in the next paragraph reach the model even if a similar passage
elsewhere ranked higher in direct search.

With at least two result slots, the runtime can admit one qualifying neighbor
from outside the original ranked set. Older chunks without generation-bound
positions retain vector retrieval. A superseded upload cannot supply neighbors.
When the runtime uses neighboring passages, inspect the owner-visible
`attempt_manifest` artifact's `knowledge_document_adjacency.results`. Each
row records its vector rank, neighbor rank (`graph_rank`), originating chunk
where applicable, and final position (`fused_rank`). The runtime numbers the
current sources it includes in the answer prompt. Superseded sources remain
available for historical assessment. [RC.7 retrieval implementation](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f937f9d6a8ed263cac91675eef398e5d5b/src/uar/rag/retrieval.rs) · [Numbered citation design](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f937f9d6a8ed263cac91675eef398e5d5b/docs/adr/0008-rag-citation-stream.md)

## Read a claim assessment

In a knowledge-reviewed run, look for an artifact with type
`knowledge_claim_assessment` and read its `claims` array. Compare the quote
under `evidence` with the numbered citation and the proposition in the
answer. UAR checks the source version and UTF-8 byte range against the
owner-accessible passage. A model judges the meaning of the quotation, so a
reader may still disagree with its interpretation.

| Claim verdict | What the reader sees |
|---|---|
| `supported` | The claim and a citation to a current supporting passage. |
| `insufficient` | An uncertainty statement. This includes an unavailable judge or a claim without qualifying support. |
| `conflicting` | Quotations from independent current documents that disagree. |
| `stale` | A notice that the available supporting evidence has been superseded. |

The review uses the completed answer's model endpoint when available and
within the run's budget. UAR rechecks the source and its access policy before
releasing derived content. If a source changes or access is withdrawn during
the run, `knowledge_evidence_blocked` can end delivery. A request for structured
output can return `structured_output_invalid` when review cannot support the
answer in the requested schema. [RC.7 claim assessment](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f937f9d6a8ed263cac91675eef398e5d5b/src/uar/rag/verification/claims.rs) · [Run delivery](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f937f9d6a8ed263cac91675eef398e5d5b/src/uar/runtime/manager.rs)

## Evaluate retrieval and answer quality

For a single answer, retain the query, run ID, source revision, cited span,
and observed verdict. For a comparison across releases, keep the corpus,
embedding model, generation model and judge fixed. The local RAG evaluation
suite includes 14 frozen question/context/reference examples for comparing
answers. The separate BEIR runner reports retrieval precision, recall and
NDCG. The RC.7 source includes the runners and fixtures. Its benchmark
directory contains no dated score to use as a release-wide quality result.
[Frozen RAG examples](https://github.com/Prometheus-AGS/universal-agent-runtime/tree/7400f7f937f9d6a8ed263cac91675eef398e5d5b/evals/rag-golden-set) · [BEIR benchmark and reporting limits](https://github.com/Prometheus-AGS/universal-agent-runtime/blob/7400f7f937f9d6a8ed263cac91675eef398e5d5b/docs/rag-benchmark/README.md)
