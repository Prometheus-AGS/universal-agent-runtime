//! AgentNode — delegates execution to a local or remote agent.
//!
//! # Routing
//!
//! | `agent_id_or_url` | Routing |
//! |-------------------|---------|
//! | Starts with `http://` or `https://` | Remote — calls the URL via A2A JSON-RPC 2.0 |
//! | Any other string | Local — spawns a persisted child through the host's thread service |
//!
//! # State keys read
//! - `_agent_input` — the message text to send (falls back to the last user message in
//!   `state.messages`, or an empty string).
//!
//! # State keys written
//! - `_agent_result_{node_id}` — typed persisted child outcome.
//! - `_agent_thread_id_{node_id}` — persisted child identity.
//! - `_agent_output_{node_id}` — answer text returned by either a local or remote agent,
//!   with inline reasoning excluded.

use async_trait::async_trait;
use tracing::{debug, warn};

use crate::uar::runtime::graph::types::{GraphContext, GraphNode, GraphState, NodeResult};
use crate::uar::runtime::thread::{
    AgentThreadResult,
    spawn::{AgentSpawnRequest, HistoryForkMode},
};

/// A graph node that delegates to another agent through the run's thread service
/// (local IDs) or A2A (remote URLs).
pub struct AgentNode {
    id: String,
    /// Agent ID (local) or full A2A endpoint URL (remote).
    agent_id_or_url: String,
    history_fork: HistoryForkMode,
    selected_local: bool,
    configured_remote: bool,
}

impl AgentNode {
    /// Create a new `AgentNode`.
    ///
    /// Pass a URL (`https://...`) for a remote A2A agent or an agent ID string
    /// for a registered local artifact executed through the shared turn kernel.
    #[must_use]
    pub fn new(id: impl Into<String>, agent_id_or_url: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            agent_id_or_url: agent_id_or_url.into(),
            history_fork: HistoryForkMode::None,
            selected_local: false,
            configured_remote: false,
        }
    }

    /// The standalone host has already resolved this peer against its trust configuration.
    #[cfg(feature = "server")]
    pub(crate) fn for_configured_peer(agent_id: String, endpoint: String) -> Self {
        let mut node = Self::new(agent_id, endpoint);
        node.configured_remote = true;
        node
    }

    /// Execute the registered local target selected by a live-roster router.
    /// Both `_route` and `_agent_roster_revision` must be supplied by routing.
    #[must_use]
    pub fn selected_local(id: impl Into<String>) -> Self {
        let mut node = Self::new(id, String::new());
        node.selected_local = true;
        node
    }

    /// Select how much parent dialogue the local child inherits. System
    /// instructions and tool traffic are never copied by the thread service.
    #[must_use]
    pub fn with_history_fork(mut self, mode: HistoryForkMode) -> Self {
        self.history_fork = mode;
        self
    }

    fn is_remote(&self) -> bool {
        self.configured_remote
            || self.agent_id_or_url.starts_with("http://")
            || self.agent_id_or_url.starts_with("https://")
    }

    fn output_key(&self) -> String {
        format!("_agent_output_{}", self.id)
    }

    async fn execute_local(
        &self,
        state: GraphState,
        ctx: &GraphContext,
        input_text: &str,
    ) -> NodeResult {
        let Some(delegate) = &ctx.thread_delegate else {
            return NodeResult::Error(
                state,
                "Graph child execution requires a host thread service".into(),
            );
        };
        let mut resume_state = state.clone();
        resume_state.set("_client_tool_resume_node", &self.id);
        let artifact_id = if self.selected_local {
            match state.get::<String>("_route").filter(|id| !id.trim().is_empty()) {
                Some(id) => id,
                None => return NodeResult::Error(state, "graph_routing_selection_missing".into()),
            }
        } else {
            self.agent_id_or_url.clone()
        };
        let request = AgentSpawnRequest {
            artifact_id,
            delegated_prompt: input_text.to_owned(),
            task_name: None,
            history_fork: self.history_fork,
        };
        let result = if self.selected_local {
            let Some(roster_revision) = state.get::<String>("_agent_roster_revision") else {
                return NodeResult::Error(state, "graph_routing_roster_revision_missing".into());
            };
            delegate.execute_selected(
                &ctx.run_id,
                state.iteration,
                request,
                serde_json::json!(resume_state),
                &roster_revision,
            ).await
        } else {
            delegate.execute(
                &ctx.run_id,
                state.iteration,
                request,
                serde_json::json!(resume_state),
            ).await
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                return NodeResult::Error(
                    state,
                    format!("AgentNode '{}' failed: {error}", self.id),
                );
            }
        };
        if let Some(handoff) = outcome.handoff {
            if let Err(error) = delegate.publish_handoff(handoff).await {
                return NodeResult::Error(state, error.to_string());
            }
            let mut state = state;
            state.set(&format!("_agent_thread_id_{}", self.id), &outcome.turn.agent.thread_id);
            state.set("_client_tool_handoff", true);
            return NodeResult::Finished(state);
        }
        self.apply_outcome(state, outcome.turn)
    }

    fn apply_outcome(
        &self,
        mut state: GraphState,
        outcome: crate::uar::runtime::thread::control::AgentTurnOutcome,
    ) -> NodeResult {
        state.set(
            &format!("_agent_thread_id_{}", self.id),
            &outcome.agent.thread_id,
        );
        state.set(&format!("_agent_result_{}", self.id), &outcome);
        match outcome.result {
            Some(AgentThreadResult::Completed { output }) => match delegated_contribution(output) {
                Ok(answer) => {
                    if self.configured_remote {
                        state.data.remove("_agent_roster_revision");
                        state.set("_route", &self.id);
                    }
                    state.set(&self.output_key(), answer);
                    NodeResult::Continue(state)
                }
                Err(MissingAnswer::ReasoningOnly) => {
                    NodeResult::Error(state, DELEGATED_ANSWER_REASONING_ONLY.into())
                }
                Err(MissingAnswer::Empty) => NodeResult::Error(
                    state,
                    format!("AgentNode '{}' returned empty output", self.id),
                ),
            },
            Some(AgentThreadResult::Failed { code, message }) => NodeResult::Error(
                state,
                format!("AgentNode '{}' child failed ({code}): {message}", self.id),
            ),
            Some(AgentThreadResult::Yielded { .. }) => NodeResult::Error(state,"Team continuation requires its durable team controller".into()),
            Some(AgentThreadResult::Cancelled) => NodeResult::Error(
                state,
                format!("AgentNode '{}' child was cancelled", self.id),
            ),
            None => NodeResult::Error(state, "Terminal child has no result".into()),
        }
    }
}

impl std::fmt::Debug for AgentNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentNode")
            .field("id", &self.id)
            .field("agent_id_or_url", &self.agent_id_or_url)
            .finish()
    }
}

pub(crate) const DELEGATED_ANSWER_REASONING_ONLY: &str = "delegated_answer_missing: reasoning_only";

/// Why a completed child produced no contribution.
#[derive(Debug, PartialEq, Eq)]
enum MissingAnswer {
    ReasoningOnly,
    Empty,
}

/// A delegated contribution is answer text only. Output without inline
/// reasoning is kept as written; otherwise reasoning is excluded, and
/// reasoning alone is not an answer.
fn delegated_contribution(output: String) -> Result<String, MissingAnswer> {
    let split = crate::llm::inline_reasoning::split_inline_reasoning(&output);
    if !split.had_reasoning {
        return if output.trim().is_empty() { Err(MissingAnswer::Empty) } else { Ok(output) };
    }
    if split.answer.is_empty() {
        Err(MissingAnswer::ReasoningOnly)
    } else {
        Ok(split.answer)
    }
}

#[async_trait]
impl GraphNode for AgentNode {
    fn id(&self) -> &str {
        &self.id
    }

    async fn execute(&self, state: GraphState, ctx: &GraphContext) -> NodeResult {
        // Determine the input message for the delegated agent.
        let input_text: String = state
            .get::<String>("_agent_input")
            .or_else(|| {
                state
                    .messages
                    .iter()
                    .rev()
                    .find(|message| {
                        message.get("role").and_then(|role| role.as_str()) == Some("user")
                    })
                    .and_then(|m| m.get("content").and_then(|c| c.as_str()).map(String::from))
            })
            .unwrap_or_default();

        if !self.is_remote() {
            debug!(
                run_id = %ctx.run_id,
                node_id = %self.id,
                agent_id = %self.agent_id_or_url,
                "AgentNode delegating locally"
            );
            return self.execute_local(state, ctx, &input_text).await;
        }

        if let Some(host) = &ctx.tool_host
            && let Err(error) = host.check_remote_compatibility(&ctx.run_id)
        {
            return NodeResult::Error(state, error.to_string());
        }
        if !matches!(
            self.history_fork,
            HistoryForkMode::None | HistoryForkMode::LastTurns(0)
        ) {
            return NodeResult::Error(
                state,
                "Remote A2A delegation does not support parent history forking".into(),
            );
        }
        let url = self.agent_id_or_url.clone();

        debug!(
            run_id = %ctx.run_id,
            node_id = %self.id,
            endpoint = %url,
            is_remote = self.is_remote(),
            "AgentNode delegating"
        );

        let Some(delegate) = &ctx.thread_delegate else {
            return NodeResult::Error(
                state,
                "Remote graph child execution requires a host thread service".into(),
            );
        };
        match delegate
            .execute_remote(&ctx.run_id, state.iteration, url.clone(), input_text)
            .await
        {
            Ok(outcome) => self.apply_outcome(state, outcome),
            Err(e) => {
                warn!(
                    run_id = %ctx.run_id,
                    node_id = %self.id,
                    endpoint = %url,
                    error = %e,
                    "AgentNode delegation failed"
                );
                NodeResult::Error(state, format!("AgentNode '{}' failed: {e}", self.id))
            }
        }
    }
}

/// Last node of the installed registered-agent graph. Attribution belongs
/// to this step and its answer is the input consumed by the host publisher.
pub(crate) struct DeliverAnswer;

#[async_trait]
impl GraphNode for DeliverAnswer {
    fn id(&self) -> &str { "deliver-answer" }

    async fn execute(&self, mut state: GraphState, _ctx: &GraphContext) -> NodeResult {
        let Some(route) = state.get::<String>("_route") else {
            return NodeResult::Error(state, "graph_routing_selection_missing".into());
        };
        let Some(output) = state.get::<String>("_agent_output_selected-agent") else {
            return NodeResult::Error(state, "delegation_output_missing".into());
        };
        state.set("_delivered_answer", format!("[{route}]\n\n{output}"));
        NodeResult::Finished(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_output_is_kept_as_written() {
        assert_eq!(delegated_contribution("Water it.\n".into()), Ok("Water it.\n".into()));
    }

    #[test]
    fn closed_reasoning_is_excluded_from_the_contribution() {
        assert_eq!(
            delegated_contribution("<think>draft the signature</think>\n\nMist daily.\n\nFernwell Plant Clinic X".into()),
            Ok("Mist daily.\n\nFernwell Plant Clinic X".into())
        );
    }

    #[test]
    fn reasoning_only_output_is_not_an_answer() {
        assert_eq!(
            delegated_contribution("<think>Drafting: Fernwell Plant Clinic X\n\nWord count 1".into()),
            Err(MissingAnswer::ReasoningOnly)
        );
        assert_eq!(delegated_contribution("<think>done</think>  ".into()), Err(MissingAnswer::ReasoningOnly));
    }

    #[test]
    fn empty_output_keeps_its_existing_failure() {
        assert_eq!(delegated_contribution("  \n".into()), Err(MissingAnswer::Empty));
    }
}
