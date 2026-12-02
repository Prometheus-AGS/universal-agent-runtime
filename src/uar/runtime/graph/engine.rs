//! Graph execution engine.
//!
//! [`AgentGraph`] holds a set of [`GraphNode`]s connected by [`GraphEdge`]s
//! and drives iterative execution from the entry node until either a node
//! returns [`NodeResult::Finished`], an error occurs, or the graph has no
//! outgoing edge from the current node (natural termination).

use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, error, info};

use crate::normalized::RuntimeStepKind;
use crate::uar::domain::events::{GraphStep, NormalizedEvent, RuntimeEventSink};

use super::types::{GraphContext, GraphEdge, GraphNode, GraphState, NodeResult};

/// Versioned topology and pending delivery implementation owned by the host.
pub(crate) const DELIVERY_GRAPH_VERSION: &str = "uar.registered-agent-delivery.v1";

/// Maximum iterations before the engine stops a cycle.
const MAX_GRAPH_ITERATIONS: u32 = 1_000;

// Only the engine binds this position. Detached child workers capture the
// identity during host admission before they leave the node's future.
tokio::task_local! {
    pub(crate) static ACTIVE_GRAPH_STEP: GraphStep;
}

impl GraphStep {
    async fn emit(&self, events: Option<&dyn RuntimeEventSink>, kind: RuntimeStepKind) {
        if let Some(events) = events {
            events.emit(NormalizedEvent::RuntimeStep {
                run_id: self.run_id.clone(),
                step: self.iteration,
                kind: kind.as_str().to_owned(),
                graph: Some(self.clone()),
                tool: None,
                observed_at: Some(chrono::Utc::now()),
            }).await;
        }
    }
}

// ── AgentGraph ────────────────────────────────────────────────────────────────

/// A directed graph of processing nodes that can be executed as a single unit.
pub struct AgentGraph {
    delivery_graph: bool,
    nodes: HashMap<String, Box<dyn GraphNode>>,
    edges: Vec<GraphEdge>,
    entry_node: String,
}

impl AgentGraph {
    /// Only this concrete constructor can opt into this restoration contract.
    pub(crate) fn registered_agent_delivery() -> Self {
        use super::{AgentNode, RouterNode, nodes::agent_node::DeliverAnswer};
        use crate::uar::runtime::thread::spawn::HistoryForkMode;
        let mut graph = Self::builder("router")
            .add_node(RouterNode::for_registered_agents("router"))
            .add_node(AgentNode::selected_local("selected-agent").with_history_fork(HistoryForkMode::Full))
            .add_node(DeliverAnswer)
            .add_edge("router", "selected-agent")
            .add_edge("selected-agent", "deliver-answer")
            .build();
        graph.delivery_graph = true;
        graph
    }

    pub(crate) fn delivery_graph(&self) -> bool { self.delivery_graph }

    /// Create a builder starting from `entry`.
    pub fn builder(entry: impl Into<String>) -> AgentGraphBuilder {
        AgentGraphBuilder {
            entry_node: entry.into(),
            nodes: HashMap::new(),
            edges: Vec::new(),
        }
    }

    /// A claimed delegated result may finish a terminal node without spawning
    /// its completed child again. Graphs with outgoing edges keep their flow.
    pub(crate) fn is_terminal_node(&self, node: &str) -> bool {
        // A caller-owned tool handoff from the last agent still completes
        // directly. The attribution step has no further model or tool work.
        (self.delivery_graph && node == "selected-agent")
            || self.nodes.contains_key(node) && !self.edges.iter().any(|edge| match edge {
            GraphEdge::Direct { from, .. } | GraphEdge::Conditional { from, .. } => from == node,
        })
    }

    /// Execute the graph from the entry node.
    ///
    /// Returns the final [`GraphState`] after execution completes (normally,
    /// via a `Finished` signal, or after an error).
    pub async fn execute(&self, initial_state: GraphState, ctx: &GraphContext) -> GraphState {
        self.execute_inner(initial_state, ctx, None, None, None, None).await
    }

    /// Execute with live step boundaries on the trusted host's ordered run sink.
    /// A dropped/cancelled node future does not fabricate a finished boundary.
    pub async fn execute_with_events(
        &self,
        initial_state: GraphState,
        ctx: &GraphContext,
        events: &dyn RuntimeEventSink,
    ) -> GraphState {
        self.execute_inner(initial_state, ctx, Some(events), None, None, None).await
    }

    /// Execute through the trusted host's checkpoint and event boundaries.
    /// The checkpoint host is never passed to a node or placed in GraphContext.
    pub(crate) async fn execute_with_checkpoint_host(
        &self,
        initial_state: GraphState,
        ctx: &GraphContext,
        events: &dyn RuntimeEventSink,
        checkpoints: &crate::uar::runtime::checkpoint_host::CheckpointHost,
        cut: Option<&crate::uar::persistence::checkpoint_resume::GraphCheckpointCut>,
        budget: &crate::uar::runtime::cost_budget::ModelCallBudget,
    ) -> GraphState {
        self.execute_inner(initial_state, ctx, Some(events), Some(checkpoints), cut, Some(budget)).await
    }

    async fn execute_inner(
        &self,
        initial_state: GraphState,
        ctx: &GraphContext,
        events: Option<&dyn RuntimeEventSink>,
        checkpoints: Option<&crate::uar::runtime::checkpoint_host::CheckpointHost>,
        cut: Option<&crate::uar::persistence::checkpoint_resume::GraphCheckpointCut>,
        budget: Option<&crate::uar::runtime::cost_budget::ModelCallBudget>,
    ) -> GraphState {
        let mut state = initial_state;
        let mut current_id = match cut {
            Some(cut) if self.delivery_graph && cut.definition == DELIVERY_GRAPH_VERSION
                && cut.iteration == state.iteration && cut.next_node == "deliver-answer" => cut.next_node.clone(),
            Some(_) => {
                state.set("_error", "graph_checkpoint_definition_mismatch");
                return state;
            }
            None => state.get::<String>("_client_tool_resume_node").unwrap_or_else(|| self.entry_node.clone()),
        };
        if let Some(cut) = cut {
            // Current root/child policy, catalog and registered artifact
            // revisions must still authorize this contribution. No node or
            // model runs when the prerequisite is missing.
            let current = match &ctx.thread_delegate {
                Some(delegate) => delegate.eligible_local_agents().await.ok(),
                None => None,
            };
            if current.is_none_or(|roster| state.get::<String>("_agent_roster_revision").as_ref() != Some(&roster.revision)
                || !roster.candidates.iter().any(|candidate| candidate.id == cut.child_artifact))
            {
                state.set("_error", "graph_checkpoint_admission_denied");
                return state;
            }
        }
        state.data.remove("_client_tool_resume_node");
        // The engine owns step numbering, including after checkpoint resume;
        // a node's returned state must not reset or duplicate event identities.
        let mut step = state.iteration;
        let mut source_delivery_cut = None;

        loop {
            if let Some(budget) = budget && let Err(error) = budget.admit() {
                state.set("_error", crate::uar::runtime::cost_budget::client_failure(&error)
                    .map_or("budget_admission_failed", |(code, _)| code));
                break;
            }
            if step >= MAX_GRAPH_ITERATIONS {
                error!(
                    run_id = %ctx.run_id,
                    iteration = state.iteration,
                    "Graph exceeded max iterations — terminating"
                );
                state.set("_error", "Max graph iterations exceeded");
                break;
            }

            let node = match self.nodes.get(&current_id) {
                Some(n) => n,
                None => {
                    error!(run_id = %ctx.run_id, node_id = %current_id, "Unknown graph node");
                    state.set("_error", format!("Unknown node: {current_id}"));
                    break;
                }
            };
            if current_id == "deliver-answer" && let (Some(host), Some(cut)) = (checkpoints, source_delivery_cut.take())
                && let Err(error) = host.fence_delivery(&cut).await
            {
                error!(run_id = %ctx.run_id, %error, "Original delivery reservation could not be confirmed");
                state.set("_error", "graph_delivery_fence_unconfirmed");
                return state;
            }
            step += 1;
            state.iteration = step;

            let mut trace = state.get::<Vec<String>>("_graph_trace").unwrap_or_default();
            trace.push(current_id.clone());
            state.set("_graph_trace", trace);

            let position = GraphStep {
                run_id: ctx.run_id.clone(),
                node_id: current_id.clone(),
                iteration: step,
            };
            position.emit(events, RuntimeStepKind::Started).await;
            // The sink and checkpoint fence can yield. Recheck the shared
            // authority immediately before polling a new node.
            if let Some(budget) = budget && let Err(error) = budget.admit() {
                state.set("_error", crate::uar::runtime::cost_budget::client_failure(&error)
                    .map_or("budget_admission_failed", |(code, _)| code));
                position.emit(events, RuntimeStepKind::Failed).await;
                break;
            }
            debug!(
                run_id = %ctx.run_id,
                node_id = %current_id,
                iteration = state.iteration,
                "Executing graph node"
            );
            let result = ACTIVE_GRAPH_STEP.scope(position.clone(), node.execute(state, ctx)).await;
            state = match result {
                NodeResult::Continue(s) => s,
                NodeResult::Checkpoint(mut s) => {
                    s.iteration = step;
                    let result = match checkpoints {
                        Some(host) => host.persist(&current_id, &s).await,
                        None => Err(anyhow::anyhow!("trusted checkpoint host is unavailable")),
                    };
                    if let Err(error) = result {
                        error!(run_id = %ctx.run_id, node_id = %current_id, %error, "Checkpoint host refused save");
                        s.set("_error", "checkpoint_persistence_failed");
                        position.emit(events, RuntimeStepKind::Failed).await;
                        return s;
                    }
                    s
                }
                NodeResult::Finished(mut s) => {
                    s.iteration = step;
                    position.emit(events, RuntimeStepKind::Finished).await;
                    info!(run_id = %ctx.run_id, node_id = %current_id, "Graph finished");
                    return s;
                }
                NodeResult::Error(mut s, msg) => {
                    s.iteration = step;
                    error!(run_id = %ctx.run_id, node_id = %current_id, error = %msg, "Graph node error");
                    s.set("_error", &msg);
                    position.emit(events, RuntimeStepKind::Failed).await;
                    return s;
                }
            };
            state.iteration = step;

            if self.delivery_graph && current_id == "selected-agent" && let Some(host) = checkpoints {
                match host.persist_delivery_cut(&state).await {
                    Ok(cut) => source_delivery_cut = cut,
                    Err(error) => {
                        error!(run_id = %ctx.run_id, %error, "Graph effect checkpoint could not be confirmed");
                        state.set("_error", "graph_effect_checkpoint_unconfirmed");
                        position.emit(events, RuntimeStepKind::Failed).await;
                        return state;
                    }
                }
            }
            position.emit(events, RuntimeStepKind::Finished).await;

            match self.find_next(&current_id, &state) {
                Some(next_id) => {
                    debug!(run_id = %ctx.run_id, from = %current_id, to = %next_id, "Graph routing");
                    current_id = next_id;
                }
                None => {
                    info!(
                        run_id = %ctx.run_id,
                        node_id = %current_id,
                        "Graph terminated — no outgoing edge"
                    );
                    break;
                }
            }
        }

        state
    }

    /// Find the next node ID from `from`, consulting edge conditions.
    fn find_next(&self, from: &str, state: &GraphState) -> Option<String> {
        for edge in &self.edges {
            match edge {
                GraphEdge::Direct { from: f, to } if f.as_str() == from => {
                    return Some(to.clone());
                }
                GraphEdge::Conditional { from: f, condition } if f.as_str() == from => {
                    return Some(condition(state));
                }
                _ => {}
            }
        }
        None
    }
}

impl std::fmt::Debug for AgentGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentGraph")
            .field("entry_node", &self.entry_node)
            .field("node_count", &self.nodes.len())
            .field("edge_count", &self.edges.len())
            .finish()
    }
}

// ── Builder ───────────────────────────────────────────────────────────────────

/// Fluent builder for [`AgentGraph`].
#[allow(missing_debug_implementations)]
pub struct AgentGraphBuilder {
    entry_node: String,
    nodes: HashMap<String, Box<dyn GraphNode>>,
    edges: Vec<GraphEdge>,
}

impl AgentGraphBuilder {
    /// Add a node to the graph.
    ///
    /// The node's [`GraphNode::id`] is used as the key.
    #[must_use]
    pub fn add_node(mut self, node: impl GraphNode + 'static) -> Self {
        let id = node.id().to_string();
        self.nodes.insert(id, Box::new(node));
        self
    }

    /// Add a direct (unconditional) edge from `from` to `to`.
    #[must_use]
    pub fn add_edge(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        self.edges.push(GraphEdge::Direct {
            from: from.into(),
            to: to.into(),
        });
        self
    }

    /// Add a conditional edge from `from`.
    ///
    /// The `condition` closure is called with the current [`GraphState`] and
    /// must return the target node ID.
    #[must_use]
    pub fn add_conditional_edge(
        mut self,
        from: impl Into<String>,
        condition: impl Fn(&GraphState) -> String + Send + Sync + 'static,
    ) -> Self {
        self.edges.push(GraphEdge::Conditional {
            from: from.into(),
            condition: Arc::new(condition),
        });
        self
    }

    /// Finalise and return the [`AgentGraph`].
    #[must_use]
    pub fn build(self) -> AgentGraph {
        AgentGraph {
            delivery_graph: false,
            nodes: self.nodes,
            edges: self.edges,
            entry_node: self.entry_node,
        }
    }
}
