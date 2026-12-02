//! A2A task projection over the existing persisted-thread mailbox host.
//! Task IDs/context IDs are transport correlation, never kernel authority.

use crate::uar::security::credential_capture::AuthenticatedCredentialCapture;
use std::{collections::{BTreeSet, HashMap}, sync::Arc};
use crate::uar::{api::run_events::PublicReadRefusal, rag::authority::{KnowledgeBlocked, KnowledgeLease}, security::claims::UserContext};

use tokio::sync::{Mutex, oneshot::error::TryRecvError};

use crate::uar::runtime::{
    actor::{
        messages::{ActorOwner, ActorRunError},
        system::{ActorCollaboration, ActorSession, ActorTurn},
    },
    thread::AgentThreadResult,
};

use super::durable::{A2aBinding, A2aDispatch, A2aDispatchAttempt, A2aInitialAdmission};
use super::contract::{
    UAR_CLEANUP_CLOSED_METADATA, UAR_DELEGATION_ACK_METADATA, UAR_DELEGATION_CONTRACT_METADATA,
    UAR_USAGE_METADATA, UarDelegationAcknowledgement, UarDelegationContract, UarUsageReceipt,
};
use super::types::{Message, MessageSendParams, Part, Role, Task, TaskState, TaskStatus};

#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    #[error("task not found")]
    NotFound,
    #[error("task is active, closed, or cannot be cancelled")]
    Conflict,
    #[error("{0}")]
    Invalid(&'static str),
    #[error("agent task host failed")]
    Host(#[source] anyhow::Error),
}

impl TaskError {
    pub(super) fn read_refusal(&self) -> Option<PublicReadRefusal> {
        match self {
            Self::Invalid(code) if *code == PublicReadRefusal::ToolOutcomeUnknown.code() => Some(PublicReadRefusal::ToolOutcomeUnknown),
            Self::Invalid(code) if *code == KnowledgeBlocked::CODE => Some(PublicReadRefusal::KnowledgeBlocked),
            _ => None,
        }
    }
}

type Key = (ActorOwner, String, String);

#[derive(Default)]
struct Bindings {
    tasks: HashMap<Key, Arc<Mutex<Entry>>>,
    contexts: HashMap<Key, String>,
}

struct Entry {
    tenant_id: Option<String>,
    local_prior_runs: Vec<String>,
    actor: ActorSession,
    durable: Option<A2aBinding>,
    dispatch_attempt: Option<String>,
    task: Task,
    turn: Option<ActorTurn>,
    closed: bool,
    cleanup_pending: bool,
    held_close: Option<TaskStatus>,
    observer: Option<tokio_util::sync::CancellationToken>,
    contract: Option<UarDelegationContract>,
    run_id: Option<String>,
    accounted_run_id: Option<String>,
    usage: UarUsageReceipt,
}

impl Entry {
    fn owns_dispatch(&self, binding: &A2aBinding) -> bool {
        match binding.dispatch() {
            Some(A2aDispatch::Claimed { attempt_id }) => self.dispatch_attempt.as_ref() == Some(attempt_id),
            Some(A2aDispatch::Accepted | A2aDispatch::ObservedHistorical) => false,
            None => self.dispatch_attempt.is_none(),
        }
    }

    fn refresh(&mut self) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let record = turn
            .thread
            .borrow()
            .clone()
            .filter(|record| record.thread.run_id.as_deref() == Some(turn.run_id.as_str()));
        if let Some(record) = &record {
            let thread = &record.thread;
            self.task
                .metadata
                .insert("thread_id".into(), serde_json::json!(thread.thread_id));
            self.task
                .metadata
                .insert("root_run_id".into(), serde_json::json!(thread.root_run_id));
            self.task.metadata.insert(
                "canonical_path".into(),
                serde_json::json!(thread.canonical_path),
            );
            self.task.status.timestamp = Some(thread.updated_at.to_rfc3339());
            // A durable terminal record precedes the mailbox reply. Wait for
            // both before accepting a follow-up or reporting terminal success.
            self.task.status.state = if thread.status == crate::uar::runtime::thread::AgentThreadStatus::Waiting {
                TaskState::InputRequired
            } else { TaskState::Working };
        }
        let reply = match turn.completion.try_recv() {
            Ok(reply) => Some(reply),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Closed) => None,
        };
        let (state, message) = match reply {
            Some(Ok(record))
                if record.thread.run_id.as_deref() == Some(turn.run_id.as_str())
                    && record.thread.status.is_terminal() =>
            {
                let thread = record.thread;
                self.task
                    .metadata
                    .insert("thread_id".into(), serde_json::json!(thread.thread_id));
                self.task
                    .metadata
                    .insert("root_run_id".into(), serde_json::json!(thread.root_run_id));
                self.task.metadata.insert(
                    "canonical_path".into(),
                    serde_json::json!(thread.canonical_path),
                );
                self.task.status.timestamp = Some(thread.updated_at.to_rfc3339());
                // A compiler tool can succeed before a later model failure or
                // cancellation. Preserve its receipt without relabelling the
                // run successful. Only the exact, closed invocation is read.
                let artifacts = turn.artifacts.snapshot();
                if let Ok(artifacts) = &artifacts {
                    let existing_ids = self.task.artifacts.iter().map(|artifact| artifact.artifact_id.clone()).collect::<std::collections::HashSet<_>>();
                    self.task.artifacts.extend(artifacts.iter().filter(|artifact| !existing_ids.contains(&artifact.artifact_id)).map(|artifact| {
                        super::types::Artifact {
                            artifact_id: artifact.artifact_id.clone(),
                            name: Some(artifact.name.clone()),
                            description: Some(artifact.description.clone()),
                            parts: vec![Part::Data {
                                data: artifact.data.clone(),
                            }],
                            metadata: HashMap::new(),
                        }
                    }));
                }
                match thread.result {
                    Some(AgentThreadResult::Completed { output }) if artifacts.is_ok() => {
                        (TaskState::Completed, Some(Message::agent_text(output)))
                    }
                    Some(AgentThreadResult::Completed { .. }) => {
                        self.closed = true;
                        (
                            TaskState::Failed,
                            Some(Message::agent_text("Agent artifact receipt is unavailable")),
                        )
                    }
                    Some(AgentThreadResult::Yielded { .. }) => (TaskState::InputRequired, None),
                    Some(AgentThreadResult::Cancelled) => (TaskState::Canceled, None),
                    Some(AgentThreadResult::Failed { code, .. }) => {
                        if code.ends_with("persistence_unconfirmed") {
                            self.task.metadata.insert("context_unconfirmed".into(), serde_json::json!(true));
                        }
                        if matches!(
                            code.as_str(),
                            "thread_cleanup_unconfirmed"
                                | "sandbox_cleanup_unconfirmed"
                                | "terminal_cleanup_unconfirmed"
                        ) {
                            self.cleanup_pending = true;
                            self.closed = true;
                            self.task
                                .metadata
                                .insert("cleanup_unconfirmed".into(), serde_json::json!(true));
                        }
                        (
                            TaskState::Failed,
                            Some(Message::agent_text("Agent execution failed")),
                        )
                    }
                    None => (TaskState::Failed, None),
                }
            }
            Some(Err(ActorRunError::Stopped)) if self.closed => (TaskState::Canceled, None),
            _ => {
                // Failed/unknown host persistence is not successful execution
                // and cannot authorize another prompt on this task.
                self.closed = true;
                self.cleanup_pending = true;
                self.task
                    .metadata
                    .insert("cleanup_unconfirmed".into(), serde_json::json!(true));
                self.task
                    .metadata
                    .insert("execution_unconfirmed".into(), serde_json::json!(true));
                (
                    TaskState::Failed,
                    Some(Message::agent_text("Agent task completion is unconfirmed")),
                )
            }
        };
        if let Some(message) = &message {
            self.task.history.push(message.clone());
        }
        self.task.status = TaskStatus {
            state,
            message,
            timestamp: self.task.status.timestamp.clone(),
        };
        self.turn = None;
        self.refresh_contract_receipt();
    }

    fn refresh_contract_receipt(&mut self) {
        let Some(contract) = &self.contract else {
            return;
        };
        let remote_thread_id = self
            .task
            .metadata
            .get("thread_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        if let Ok(receipt) = UarDelegationAcknowledgement::for_contract(contract, remote_thread_id)
            && let Ok(value) = serde_json::to_value(receipt)
        {
            self.task
                .metadata
                .insert(UAR_DELEGATION_ACK_METADATA.into(), value);
        }
    }
}

/// Shared HTTP/gRPC adapter. Mailboxes own work; this registry owns only its
/// owner/artifact-qualified correlation and lossless completion receivers.
pub struct A2AThreadService {
    actors: Arc<ActorCollaboration>,
    bindings: Mutex<Bindings>,
    instance_id: Option<String>,
    full_harness: Option<Arc<crate::uar::api::full_harness::FullHarnessTaskAuthority>>,
    guardrails: crate::config::GuardrailsConfig,
    process_id: String,
    run_api: Option<Arc<crate::uar::api::routes::RunApiState>>,
}

impl std::fmt::Debug for A2AThreadService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2AThreadService").finish_non_exhaustive()
    }
}

impl A2AThreadService {
    fn carries_output(task: &Task) -> bool {
        Self::has_payload_fields(task) || task.history.iter().any(|message| message.role == Role::Agent)
    }

    fn has_payload_fields(task: &Task) -> bool {
        task.status.message.is_some() || !task.artifacts.is_empty()
            || task.metadata.contains_key(super::client_tools::CLIENT_TOOLS_EXTENSION)
            || ["uar.approvals", "uar.effect_receipts"].iter().any(|key|
                task.metadata.get(*key).and_then(serde_json::Value::as_array).is_some_and(|items| !items.is_empty()))
    }

    /// The transport retains whole snapshots. Match the queued snapshot to the
    /// host-owned sequence, so advancing the task cannot authorize older bytes.
    pub(crate) async fn authorize_task_output(&self, user: &UserContext, agent: &str, task: &Task,
        lease: &mut Option<KnowledgeLease>) -> Result<(), TaskError> {
        self.authorize_task_outputs(user, agent, std::iter::once(task), lease).await
    }

    pub(crate) async fn authorize_task_outputs<'a, I>(&self, user: &UserContext, agent: &str,
        tasks: I, lease: &mut Option<KnowledgeLease>) -> Result<(), TaskError>
    where I: IntoIterator<Item = &'a Task> + Send, I::IntoIter: Send {
        tokio::time::timeout(self.actors.run_manager().knowledge_handoff_timeout(), async {
            for task in tasks {
                self.check_task_output(user, agent, task, lease).await?;
            }
            Ok(())
        }).await.map_err(|_| TaskError::Invalid(KnowledgeBlocked::CODE))?
    }

    async fn check_task_output(&self, user: &UserContext, agent: &str, task: &Task,
        lease: &mut Option<KnowledgeLease>) -> Result<(), TaskError> {
        if !Self::carries_output(task) { return Ok(()); }
        let blocked = || TaskError::Invalid(KnowledgeBlocked::CODE);
        let owner = ActorOwner::from_verified_context(user).map_err(|_| blocked())?;
        let store = self.actors.persistence().map_err(TaskError::Host)?;
        let (runs, predecessor) = if store.supports_durable_a2a_bindings() {
            let record = store.load_a2a_binding(&durable_owner(&owner)?, agent, &task.id).await
                .map_err(TaskError::Host)?.ok_or_else(blocked)?;
            if task.context_id.as_deref() != Some(record.context_id.as_str()) { return Err(blocked()); }
            let mut runs = Vec::new();
            if let Some(initial) = &record.initial_admission
                && initial.run_id != record.run_id && !record.prior_turns.iter().any(|p| p.run_id == initial.run_id) {
                runs.push(initial.run_id.clone());
            }
            let predecessor = if task.metadata.get("run_id").and_then(serde_json::Value::as_str) == Some(record.run_id.as_str()) {
                record.prior_turns.last().cloned()
            } else { None };
            runs.extend(record.prior_turns.into_iter().map(|prior| prior.run_id));
            runs.push(record.run_id);
            (runs, predecessor)
        } else {
            let entry = self.entry(&owner, agent, &task.id).await?;
            let entry = entry.lock().await;
            let mut runs = entry.local_prior_runs.clone();
            runs.push(entry.run_id.clone().ok_or_else(blocked)?);
            (runs, None)
        };
        self.authorize_task_runs(user, &owner, agent, task, runs, predecessor.as_ref(), lease).await
    }

    async fn authorize_task_runs(&self, user: &UserContext, owner: &ActorOwner, agent: &str, task: &Task,
        mut runs: Vec<String>, predecessor: Option<&super::durable::A2aPriorTurn>,
        lease: &mut Option<KnowledgeLease>) -> Result<(), TaskError> {
        let blocked = || TaskError::Invalid(KnowledgeBlocked::CODE);
        let snapshot_run = task.metadata.get("run_id").and_then(serde_json::Value::as_str).ok_or_else(blocked)?;
        let end = runs.iter().position(|id| id == snapshot_run).ok_or_else(blocked)?;
        runs.truncate(end + 1);
        let runs: BTreeSet<_> = runs.into_iter().collect();
        // Every admitted turn appends one user message. Older v1 bindings
        // sometimes identify only the initial and current turns.
        if task.history.iter().filter(|message| message.role == Role::User).count() > runs.len() {
            return Err(blocked());
        }
        let manager = self.actors.run_manager();
        if let Some(extension) = task.metadata.get(super::client_tools::CLIENT_TOOLS_EXTENSION) {
            let store = self.actors.persistence().map_err(TaskError::Host)?;
            let owner_key = durable_owner(owner)?;
            let batch_id = extension["batch_id"].as_str().ok_or_else(blocked)?;
            let row = store.load_client_tool_continuation(&owner_key, owner.tenant_id(), agent, batch_id)
                .await.map_err(TaskError::Host)?.ok_or_else(blocked)?;
            row.validate().map_err(|_| blocked())?;
            if !runs.contains(&row.source_run_id) || row.protocol != "a2a"
                || extension.get("history") != Some(&row.visible_transcript) {
                return Err(blocked());
            }
            let (_, earlier) = row.visible_transcript.as_array().and_then(|items| items.split_last()).ok_or_else(blocked)?;
            let history = super::client_tools::ClientToolsExtension { history: earlier.to_vec(), ..Default::default() }.into_input();
            let mut sources = crate::uar::api::client_tools::history_knowledge_runs(store.as_ref(), &owner_key,
                owner.tenant_id(), agent, &history).await.map_err(|_| blocked())?;
            if let Some(source) = &row.execution_source { sources.insert(source.run_id.clone()); }
            sources.insert(row.source_run_id);
            for id in &sources {
                let run = manager.get_run_for_context(user, id).await.ok_or_else(blocked)?;
                if manager.authorize_knowledge_batch_item(user, &run, true, lease).await.is_err() {
                    let all_sources = sources.union(&runs).cloned().collect();
                    return Err(TaskError::Invalid(PublicReadRefusal::for_runs(manager, user, &all_sources).await.code()));
                }
            }
        }
        for id in &runs {
            let run = match manager.get_run_for_owner(owner, id).await {
                Some(run) => Some(run),
                None => manager.get_run_for_context(user, id).await,
            };
            let Some(run) = run else {
                // Between reservation and native registration the new user message can
                // follow an earlier reply. Only the earlier turns produced those bytes.
                if id == snapshot_run && task.history.last().is_some_and(|message| message.role == Role::User)
                    && (!Self::has_payload_fields(task)
                        || predecessor.map(|prior| prior.carried_into(task)).transpose().map_err(|_| blocked())? == Some(true)) {
                    continue;
                }
                return Err(blocked());
            };
            if run.agent_id != agent { return Err(blocked()); }
            if manager.authorize_knowledge_batch_item(user, &run, false, lease).await.is_err() {
                return Err(TaskError::Invalid(PublicReadRefusal::for_runs(manager, user, &runs).await.code()));
            }
        }
        Ok(())
    }

    fn refresh_governed_metadata(actors: &ActorCollaboration, entry: &mut Entry) {
        entry.refresh_contract_receipt();
        if entry.contract.is_some()
            && matches!(
                entry.task.status.state,
                TaskState::Completed | TaskState::Canceled | TaskState::Failed
            )
            && let Some(run_id) = &entry.run_id
        {
            if entry.accounted_run_id.as_deref() != Some(run_id) {
                let turn = actors.run_usage(run_id);
                entry.usage.total_tokens =
                    entry.usage.total_tokens.saturating_add(turn.total_tokens);
                entry.usage.cost_usd += turn.cost_usd;
                entry.accounted_run_id = Some(run_id.clone());
            }
            if let Some(contract) = &entry.contract
                && let Ok(digest) = contract.digest()
            {
                let activity = actors.run_usage(&format!("a2a:{digest}"));
                entry.usage.model_requests = activity.model_requests;
                entry.usage.tool_calls = activity.tool_calls;
            }
            if let Ok(value) = serde_json::to_value(entry.usage) {
                entry.task.metadata.insert(UAR_USAGE_METADATA.into(), value);
            }
        }
    }

    pub(crate) fn supports_client_tools(&self) -> bool {
        self.run_api.is_some() && self.actors.persistence().is_ok_and(|store|
            store.supports_durable_a2a_bindings() && store.supports_durable_client_tools())
    }

    pub fn new(actors: Arc<ActorCollaboration>) -> Self {
        Self {
            actors,
            bindings: Mutex::new(Bindings::default()),
            instance_id: None,
            full_harness: None,
            guardrails: crate::config::GuardrailsConfig::default(),
            process_id: uuid::Uuid::new_v4().to_string(),
            run_api: None,
        }
    }

    #[must_use]
    pub fn with_run_api(mut self, state: Arc<crate::uar::api::routes::RunApiState>) -> Self {
        self.run_api = Some(state);
        self
    }

    #[must_use]
    pub fn with_guardrails(mut self, guardrails: crate::config::GuardrailsConfig) -> Self {
        self.guardrails = guardrails;
        self
    }

    #[must_use]
    pub fn with_instance_id(mut self, instance_id: impl Into<String>) -> Self {
        let instance_id = instance_id.into();
        self.instance_id = (!instance_id.trim().is_empty()).then_some(instance_id);
        self
    }

    #[must_use]
    pub fn with_full_harness(
        mut self,
        authority: Arc<crate::uar::api::full_harness::FullHarnessTaskAuthority>,
    ) -> Self {
        self.full_harness = Some(authority);
        self
    }

    pub(crate) fn full_harness(
        &self,
    ) -> Option<&Arc<crate::uar::api::full_harness::FullHarnessTaskAuthority>> {
        self.full_harness.as_ref()
    }

    pub async fn send(
        &self,
        owner: &ActorOwner,
        authenticated_instance_id: Option<&str>,
        agent_id: &str,
        params: MessageSendParams,
    ) -> Result<Task, TaskError> {
        self.send_internal(owner, None, authenticated_instance_id, agent_id, params,
            AuthenticatedCredentialCapture::default(), None, None, None).await
    }

    pub(crate) async fn send_with_capture(
        &self,
        owner: &ActorOwner,
        user: &UserContext,
        authenticated_instance_id: Option<&str>,
        agent_id: &str,
        params: MessageSendParams,
        credential_capture: AuthenticatedCredentialCapture,
    ) -> Result<Task, TaskError> {
        self.send_internal(owner, Some(user), authenticated_instance_id, agent_id, params, credential_capture, None, None, None).await
    }

    /// A legacy message has no stable submission ID. Resolve only its task or
    /// current context slot; identical text may be a deliberate fresh turn.
    async fn legacy_predecessor(
        &self, owner: &ActorOwner, agent: &str, params: &MessageSendParams,
        contract: Option<&UarDelegationContract>,
    ) -> Result<Option<super::durable::A2aBinding>, TaskError> {
        let store = self.actors.persistence().map_err(TaskError::Host)?;
        let owner_key = durable_owner(owner)?;
        let previous = if let Some(id) = &params.task_id {
            Some(store.load_a2a_binding(&owner_key, agent, id).await
                .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?)
        } else if let Some(context) = &params.context_id {
            store.load_a2a_context_binding(&owner_key, agent, context).await.map_err(TaskError::Host)?
        } else { None };
        let Some(previous) = previous else { return Ok(None); };
        if params.context_id.as_ref().is_some_and(|context| context != &previous.context_id) {
            return Err(TaskError::Invalid("task and context do not match"));
        }
        if !previous.legacy {
            // Only v1 owns v1 same-task continuation and approval admission.
            return if params.task_id.is_some() { Err(TaskError::Conflict) } else { Ok(None) };
        }
        if previous.contract.as_ref() != contract {
            return Err(TaskError::Invalid("task cannot change its UAR delegation contract"));
        }
        self.get_durable(owner, agent, &previous.task_id).await?;
        let current = store.load_a2a_binding(&owner_key, agent, &previous.task_id).await
            .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
        if current.run_id != previous.run_id || current.cancellation_requested || !current.context_closed()
            || !matches!(current.task.status.state, TaskState::Completed | TaskState::Failed) {
            return Err(TaskError::Conflict);
        }
        Ok(Some(current))
    }

    async fn send_internal(
        &self,
        owner: &ActorOwner,
        user: Option<&UserContext>,
        authenticated_instance_id: Option<&str>,
        agent_id: &str,
        params: MessageSendParams,
        credential_capture: AuthenticatedCredentialCapture,
        reservation: Option<(String, String)>,
        prepared_client_tools: Option<crate::uar::runtime::turn::client_tools::ClientToolInput>,
        authorized_predecessor: Option<(String, u64)>,
    ) -> Result<Task, TaskError> {
        // Only the v1 boundary supplies a reservation. Legacy correlation is
        // allocated below, after protocol-specific capability and policy checks.
        let legacy = reservation.is_none();
        let mut client_tools = prepared_client_tools.or(
            super::client_tools::ClientToolsExtension::parse(&params.metadata)
                .map_err(TaskError::Invalid)?.map(|extension| extension.into_input())
        );
        if let Some(input) = &client_tools {
            input.validate().map_err(|_| TaskError::Invalid("Caller-tools declaration is invalid"))?;
        }
        if client_tools.is_some() && legacy {
            return Err(TaskError::Invalid("Caller tools require the durable A2A 1.0 interface"));
        }
        if params.message.role != Role::User
            || params.message.parts.is_empty()
            || params
                .message
                .parts
                .iter()
                .any(|part| !matches!(part, Part::Text { .. }))
        {
            return Err(TaskError::Invalid(
                "agent input must contain user text parts",
            ));
        }
        let content = params
            .message
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if content.trim().is_empty() {
            return Err(TaskError::Invalid("agent input must not be empty"));
        }

        if let Some(input) = &mut client_tools
            && input.history.is_empty() {
            input.history.push(serde_json::json!({"role": "user", "content": content}));
        }

        // Input guardrails: screen A2A input for injection/PII (#328).
        if let Some(finding) = crate::uar::guardrails::screen_input(&content, &self.guardrails) {
            crate::uar::telemetry::metrics::record_guardrail_flagged(finding.category.as_str());
            tracing::warn!(
                category = %finding.category.as_str(),
                reason = %finding.reason,
                "A2A input flagged by guardrail"
            );
            let should_block = match finding.category {
                crate::uar::guardrails::GuardrailCategory::Injection => {
                    self.guardrails.block_on_injection
                }
                crate::uar::guardrails::GuardrailCategory::Pii => self.guardrails.block_on_pii,
            };
            if should_block {
                return Err(TaskError::Invalid("Input rejected by guardrail policy"));
            }
        }

        let contract = params
            .metadata
            .get(UAR_DELEGATION_CONTRACT_METADATA)
            .map(|value| {
                serde_json::from_value::<UarDelegationContract>(value.clone())
                    .map_err(|_| TaskError::Invalid("UAR delegation contract is malformed"))
            })
            .transpose()?;
        if let Some(contract) = &contract {
            contract
                .validate()
                .map_err(|_| TaskError::Invalid("UAR delegation contract is invalid"))?;
            if contract.owner_id != owner.user_id()
                || authenticated_instance_id != Some(contract.source_instance_id.as_str())
                || contract.target_agent_id != agent_id
                || self.instance_id.as_deref() != Some(contract.target_instance_id.as_str())
            {
                return Err(TaskError::Invalid(
                    "UAR delegation contract does not match the authenticated peer or target",
                ));
            }
        }
        let store = self.actors.persistence().map_err(TaskError::Host)?;
        let mut predecessor = None;
        let reservation = if legacy && store.supports_durable_a2a_bindings() {
            predecessor = self.legacy_predecessor(owner, agent_id, &params, contract.as_ref()).await?;
            if let (Some(user), Some(before)) = (user, &predecessor) {
                self.authorize_task_output(user, agent_id, &before.task, &mut None).await?;
            }
            let id = predecessor.as_ref().map(|previous| previous.task_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            Some((id, uuid::Uuid::new_v4().to_string()))
        } else { reservation };
        let entry = {
            let mut bindings = self.bindings.lock().await;
            let initial_v1 = !legacy && params.task_id.is_none();
            let local_initial = reservation.as_ref().filter(|_| initial_v1)
                .and_then(|(id, _)| bindings.tasks.get(&(owner.clone(), agent_id.to_owned(), id.clone())).map(|_| id.clone()));
            let existing = local_initial.or_else(|| params.task_id.clone().filter(|_| predecessor.is_none())).or_else(|| {
                if reservation.is_some() { return None; }
                params.context_id.as_ref().and_then(|context| {
                    bindings
                        .contexts
                        .get(&(owner.clone(), agent_id.to_owned(), context.clone()))
                        .cloned()
                })
            });
            match existing {
                Some(id) => bindings
                    .tasks
                    .get(&(owner.clone(), agent_id.to_owned(), id))
                    .cloned()
                    .ok_or(TaskError::NotFound)?,
                None => {
                    let id = reservation.as_ref().map_or_else(
                        || uuid::Uuid::new_v4().to_string(), |(id, _)| id.clone());
                    let context_id = predecessor.as_ref().map(|before| before.context_id.clone())
                        .or_else(|| params.context_id.clone()).unwrap_or_else(|| id.clone());
                    let prior_history = if predecessor.is_some() {
                        Some(self.actors.load_a2a_history(owner, &id, agent_id, &context_id, true)
                            .await.map_err(TaskError::Host)?)
                    } else { None };
                    let mut task = predecessor.as_ref().map(|before| before.task.clone()).unwrap_or_else(|| Task {
                        id: id.clone(), context_id: Some(context_id.clone()),
                        status: TaskStatus { state: TaskState::Submitted, message: None, timestamp: None },
                        history: Vec::new(), artifacts: Vec::new(), metadata: HashMap::new(),
                    });
                    task.status = TaskStatus { state: TaskState::Submitted, message: None,
                        timestamp: Some(chrono::Utc::now().to_rfc3339()) };
                    task.metadata.retain(|key, _| key == UAR_USAGE_METADATA);
                    task.metadata.insert("agent_id".into(), serde_json::json!(agent_id));
                    let durable = if let Some((_, digest)) = &reservation {
                        let mut accepted = task.clone();
                        accepted.history.push(params.message.clone());
                        let run_id = uuid::Uuid::new_v4().to_string();
                        accepted.metadata.insert("run_id".into(), serde_json::json!(run_id));
                        let mut prior_turns = Vec::new();
                        if let Some(before) = &predecessor {
                            prior_turns.clone_from(&before.prior_turns);
                            prior_turns.push(before.native_turn().map_err(TaskError::Host)?);
                        }
                        let record = super::durable::A2aBinding {
                            schema_version: 1, owner_key: durable_owner(owner)?, agent_id: agent_id.into(),
                            task_id: id.clone(), context_id: context_id.clone(),
                            revision: match &predecessor {
                                Some(before) => before.revision.checked_add(1).ok_or(TaskError::Conflict)?,
                                None => 1,
                            },
                            process_id: self.process_id.clone(), runtime_epoch: Some(self.actors.run_manager().runtime_epoch().to_owned()),
                            initial_admission: initial_v1.then(|| A2aInitialAdmission {
                                run_id: run_id.clone(), request_digest: digest.clone(), dispatch: A2aDispatch::Accepted,
                            }),
                            run_id, request_digest: digest.clone(), legacy, prior_turns, usage_run_id: None,
                            cancellation_requested: false,
                            task: accepted, contract: contract.clone(),
                        };
                        let reserved = match &predecessor {
                            Some(before) => store.compare_and_swap_a2a_binding(before, &record).await,
                            None => store.create_a2a_binding(&record).await,
                        }.map_err(TaskError::Host)?;
                        if reserved {
                            Some(record)
                        } else if initial_v1 {
                            let authoritative = store.load_a2a_binding(&record.owner_key, agent_id, &id).await
                                .map_err(TaskError::Host)?.ok_or(TaskError::Conflict)?;
                            if authoritative.initial_digest() != digest || authoritative.context_id != context_id
                                || authoritative.contract != contract || authoritative.legacy {
                                return Err(TaskError::Invalid("messageId already identifies a different message"));
                            }
                            if !authoritative.unclaimed() || authoritative.cancellation_requested {
                                drop(bindings);
                                return self.initial_snapshot(owner, agent_id, &id, digest).await;
                            }
                            Some(authoritative)
                        } else { return Err(TaskError::Conflict); }
                    } else { None };
                    if predecessor.is_some() && let Some(old) = bindings.tasks.get(&(owner.clone(), agent_id.to_owned(), id.clone())) {
                        // The slot and old revision have been claimed. Retire
                        // the previous mailbox before installing the protected transcript.
                        old.lock().await.actor.stop().await.map_err(TaskError::Host)?;
                    }
                    let actor_name = format!("a2a-{id}");
                    let actor = if durable.is_some() {
                        self.actors.spawn_a2a_session(owner, &id, agent_id, &context_id, contract.as_ref(), prior_history).await
                    } else { match &contract {
                        Some(contract) => {
                            self.actors
                                .spawn_governed_session(
                                    owner,
                                    actor_name,
                                    agent_id.to_owned(),
                                    contract.execution_policy(),
                                    contract.presentation_negotiation.clone(),
                                    contract.budgets.clone(),
                                    contract.usage_grant.clone(),
                                    contract.sandbox.clone(),
                                    format!("a2a:{}", contract.digest().map_err(TaskError::Host)?),
                                )
                                .await
                        }
                        None => {
                            self.actors
                                .spawn_session(owner, actor_name, agent_id.to_owned(), None)
                                .await
                        }
                    }}
                    .map_err(TaskError::Host)?;
                    let usage = task.metadata.get(UAR_USAGE_METADATA).cloned()
                        .map(serde_json::from_value).transpose().map_err(|error| TaskError::Host(error.into()))?
                        .unwrap_or_default();
                    let entry = Arc::new(Mutex::new(Entry {
                        tenant_id: owner.tenant_id().map(str::to_owned),
                        actor,
                        local_prior_runs: Vec::new(),
                        dispatch_attempt: initial_v1.then(|| uuid::Uuid::new_v4().to_string()),
                        durable,
                        turn: None,
                        closed: false,
                        cleanup_pending: false,
                        held_close: None, observer: None,
                        contract: contract.clone(),
                        run_id: None,
                        accounted_run_id: None,
                        usage,
                        task,
                    }));
                    bindings.tasks.insert(
                        (owner.clone(), agent_id.to_owned(), id.clone()),
                        Arc::clone(&entry),
                    );
                    bindings
                        .contexts
                        .insert((owner.clone(), agent_id.to_owned(), context_id), id);
                    entry
                }
            }
        };
        let entry_handle = Arc::clone(&entry);
        let mut entry = entry.lock().await;
        entry.refresh();
        if entry.durable.is_none() && Self::carries_output(&entry.task) && let Some(user) = user {
            let mut runs = entry.local_prior_runs.clone();
            runs.extend(entry.run_id.iter().cloned());
            tokio::time::timeout(self.actors.run_manager().knowledge_handoff_timeout(),
                self.authorize_task_runs(user, owner, agent_id, &entry.task, runs, None, &mut None))
                .await.map_err(|_| TaskError::Invalid(KnowledgeBlocked::CODE))??;
        }
        if let Some((run, revision)) = &authorized_predecessor {
            let (id, digest) = reservation.as_ref().ok_or(TaskError::Conflict)?;
            let current = store.load_a2a_binding(&durable_owner(owner)?, agent_id, id).await
                .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
            if current.run_id != *run || current.revision != *revision {
                drop(entry);
                return self.accepted_continuation(owner, agent_id, current, digest).await;
            }
        }
        if !legacy && params.task_id.is_none() && let Some(before) = &entry.durable {
            let (id, digest) = reservation.as_ref().ok_or(TaskError::Conflict)?;
            if before.initial_digest() != digest || before.contract != contract {
                return Err(TaskError::Invalid("messageId already identifies a different message"));
            }
            if entry.run_id.is_some() {
                let current = store.load_a2a_binding(&before.owner_key, agent_id, id).await
                    .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
                if !current.unclaimed() || current.cancellation_requested
                    || entry.turn.is_some() {
                    drop(entry);
                    return self.initial_snapshot(owner, agent_id, id, digest).await;
                }
                // The previous envelope ended without winning a claim. Only
                // the durable unclaimed row permits another admitted delivery.
                entry.actor.stop().await.map_err(TaskError::Host)?;
                entry.actor = self.actors.spawn_a2a_session(owner, id, agent_id, &current.context_id,
                    current.contract.as_ref(), None).await.map_err(TaskError::Host)?;
                entry.task = current.task.clone();
                entry.task.history.clear();
                entry.durable = Some(current);
                entry.dispatch_attempt = Some(uuid::Uuid::new_v4().to_string());
                entry.run_id = None;
                entry.closed = false;
                entry.cleanup_pending = false;
                entry.held_close = None;
                entry.accounted_run_id = None;
                entry.usage = UarUsageReceipt::default();
                entry.observer = None;
            }
        }
        if entry.closed || entry.turn.is_some() {
            return Err(TaskError::Conflict);
        }
        if entry.contract != contract {
            return Err(TaskError::Invalid(
                "task cannot change its UAR delegation contract",
            ));
        }
        if params
            .context_id
            .as_ref()
            .is_some_and(|context| entry.task.context_id.as_ref() != Some(context))
        {
            return Err(TaskError::Invalid("task and context do not match"));
        }
        let turn = if let Some(mut record) = entry.durable.clone() {
            if !legacy && !entry.task.history.is_empty() {
                // A public get may have committed approval/status metadata
                // after the local projection. Rebase on that exact same run,
                // never on a continuation or cancellation won by another caller.
                let current = self.actors.persistence().map_err(TaskError::Host)?
                    .load_a2a_binding(&record.owner_key, &record.agent_id, &record.task_id)
                    .await.map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
                let (expected_run, expected_revision) = authorized_predecessor.as_ref().ok_or(TaskError::Conflict)?;
                if current.run_id != *expected_run || current.revision != *expected_revision {
                    let (_, digest) = reservation.as_ref().ok_or(TaskError::Conflict)?;
                    drop(entry);
                    return self.accepted_continuation(owner, agent_id, current, digest).await;
                }
                if current.run_id != record.run_id || current.process_id != record.process_id
                    || current.cancellation_requested { return Err(TaskError::Conflict); }
                let user = user.ok_or(TaskError::Conflict)?;
                self.authorize_task_output(user, agent_id, &current.task, &mut None).await?;
                record = current;
                let before = record.clone();
                record.prior_turns.push(before.native_turn().map_err(TaskError::Host)?);
                if record.initial_admission.is_none() { record.initial_admission = before.historical_initial(); }
                record.revision = record.revision.checked_add(1).ok_or(TaskError::Conflict)?;
                record.run_id = uuid::Uuid::new_v4().to_string();
                record.cancellation_requested = false;
                record.request_digest = reservation.as_ref().ok_or(TaskError::Conflict)?.1.clone();
                record.task.history.push(params.message.clone());
                record.task.status.state = TaskState::Submitted;
                record.task.status.message = None;
                record.task.metadata.insert("run_id".into(), serde_json::json!(record.run_id));
                record.process_id = self.process_id.clone();
                record.runtime_epoch = self.run_api.as_ref().map(|state|state.manager.runtime_epoch().to_owned());
                if !self.actors.persistence().map_err(TaskError::Host)?
                    .compare_and_swap_a2a_binding(&before, &record).await.map_err(TaskError::Host)? {
                    let (id, digest) = reservation.as_ref().ok_or(TaskError::Conflict)?;
                    drop(entry);
                    let winner = store.load_a2a_binding(&before.owner_key, agent_id, id).await
                        .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
                    return self.accepted_continuation(owner, agent_id, winner, digest).await;
                }
                entry.durable = Some(record.clone());
                entry.dispatch_attempt = None;
            }
            let attempt = entry.dispatch_attempt.as_ref().map(|id| A2aDispatchAttempt {
                task_id: record.task_id.clone(), digest: record.request_digest.clone(),
                process_id: self.process_id.clone(), attempt_id: id.clone(),
            });
            entry.actor.submit_authorized_prompt_with_client_tools(owner, record.run_id, content, credential_capture, client_tools, attempt)
        } else {
            entry.actor.submit_authorized_prompt_with_client_tools(
                owner,
                uuid::Uuid::new_v4().to_string(),
                content,
                credential_capture,
                client_tools,
                None,
            )
        }.map_err(TaskError::Host)?;
        // Publication is synchronous after enqueue: request cancellation cannot
        // abandon the completion receiver between dispatch and registration.
        entry.task.history.push(params.message);
        entry.task.metadata.retain(|key, _| {
            key == "agent_id" || key == UAR_DELEGATION_ACK_METADATA || key == UAR_USAGE_METADATA
        });
        entry
            .task
            .metadata
            .insert("run_id".into(), serde_json::json!(turn.run_id));
        if entry.durable.is_none() && let Some(prior) = entry.run_id.take() {
            entry.local_prior_runs.push(prior);
        }
        entry.run_id = Some(turn.run_id.clone());
        entry.task.status = TaskStatus {
            state: TaskState::Working,
            message: None,
            timestamp: Some(chrono::Utc::now().to_rfc3339()),
        };
        entry.turn = Some(turn);
        entry.refresh();
        Self::refresh_governed_metadata(&self.actors, &mut entry);
        if entry.durable.is_some() {
            let persistence = self.actors.persistence().map_err(TaskError::Host)?;
            // This observer retains completion correlation after an HTTP caller
            // disconnects. It never submits or executes a run.
            let observed_run = entry.run_id.clone();
            let observed_attempt = entry.dispatch_attempt.clone();
            let actors = Arc::clone(&self.actors);
            let manager = Arc::clone(actors.run_manager());
            let scope = manager.lifecycle_scope();
            // Enqueueing an actor turn precedes manager run registration. Keep
            // the exact mailbox completion as an observation source even when
            // admission fails before a run event channel can be installed.
            if entry.turn.is_none() && entry.contract.is_none() && entry.dispatch_attempt.is_none() {
                self.persist_projection(&mut entry).await?;
                return Ok(entry.task.clone());
            }
            let mut registrations = manager.subscribe_run_registrations();
            let mut committed_work = manager.subscribe_committed_work();
            let mut events = manager.subscribe(observed_run.as_deref().unwrap_or_default()).await;
            let cancellation = scope.cancellation_token();
            let observer = tokio_util::sync::CancellationToken::new();
            let observing = observer.clone().drop_guard();
            entry.observer = Some(observer);
            if scope.spawn("a2a-durable-projection", async move {
                let _observing = observing;
                let mut ready_completion = None;
                // Extract only after lifecycle admission. Rejected task admission
                // must leave Entry's original completion receiver untouched.
                let (mut actor_completion, mut completion_sender) = {
                    let mut entry = entry_handle.lock().await;
                    if entry.run_id != observed_run || entry.dispatch_attempt != observed_attempt { return Ok(()); }
                    match entry.turn.as_mut() {
                        Some(turn) => {
                            let (sender, receiver) = tokio::sync::oneshot::channel();
                            (Some(std::mem::replace(&mut turn.completion, receiver)), Some(sender))
                        }
                        None => (None, None),
                    }
                };
                let outcome = async {
                let mut first_snapshot = true;
                loop {
                    if cancellation.is_cancelled() { return Ok(()); }
                    if !first_snapshot {
                        tokio::select! {
                            _ = cancellation.cancelled() => return Ok(()),
                            completed = async {
                                match &mut actor_completion {
                                    Some(completion) => completion.await,
                                    None => std::future::pending().await,
                                }
                            } => {
                                actor_completion = None;
                                ready_completion = Some(completed);
                            },
                            event = async {
                                match &mut events {
                                    Some(events) => events.recv().await,
                                    None => std::future::pending().await,
                                }
                            } => match event {
                                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                    return Err(anyhow::anyhow!("A2A durable projection lost its run event source"));
                                }
                            },
                            changed = registrations.changed() => {
                                if changed.is_err() {
                                    return Err(anyhow::anyhow!("A2A durable projection lost its run registration source"));
                                }
                            },
                            changed = committed_work.changed() => {
                                if changed.is_err() {
                                    return Err(anyhow::anyhow!("A2A durable projection lost its committed-work source"));
                                }
                            },
                        }
                    }
                    first_snapshot = false;
                    if events.is_none() {
                        events = manager.subscribe(observed_run.as_deref().unwrap_or_default()).await;
                    }
                    let mut entry = entry_handle.lock().await;
                    if entry.run_id != observed_run || entry.dispatch_attempt != observed_attempt { return Ok(()); }
                    if let Some(before) = &entry.durable {
                        match persistence.load_a2a_binding(&before.owner_key, &before.agent_id, &before.task_id).await {
                            Ok(Some(current)) if current.run_id == before.run_id
                                && (entry.owns_dispatch(&current) || current.unclaimed()) => {
                                entry.durable = Some(current);
                            }
                            _ => {
                                // The other host's claim cannot wake our local
                                // waiters. Publish the observed loss before exit.
                                manager.notify_committed_work();
                                return Ok(());
                            }
                        }
                    }
                    // Keep completion private until cancellation and projection can
                    // be serialized under this exact entry. GET cannot drain it first.
                    if let Some(completed) = ready_completion.take()
                        && let Some(sender) = completion_sender.take()
                        && let Ok(result) = completed {
                        let _ = sender.send(result);
                    }
                    entry.refresh();
                    let needs_close = entry.durable.as_ref().is_some_and(|record| record.cancellation_requested)
                        || entry.held_close.is_some()
                        || (entry.contract.is_some() && entry.task.status.state == TaskState::Canceled);
                    let closing = needs_close && entry.task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) != Some(&serde_json::Value::Bool(true));
                    if closing {
                        entry.closed = true;
                        entry.cleanup_pending = true;
                        entry.task.metadata.insert("cleanup_unconfirmed".into(), serde_json::json!(true));
                        let stopped = entry.actor.stop().await;
                        entry.refresh();
                        if let Err(error) = stopped {
                            tracing::error!(%error, "A2A cancellation cleanup remains unconfirmed");
                            entry.task.status.state = TaskState::Failed;
                        } else {
                            entry.cleanup_pending = false;
                            if let Some(status) = entry.held_close.take() { entry.task.status = status; }
                            entry.task.metadata.remove("cleanup_unconfirmed");
                            entry.task.metadata.insert(UAR_CLEANUP_CLOSED_METADATA.into(), serde_json::json!(true));
                        }
                    }
                    entry.refresh();
                    let settled = entry.turn.is_none();
                    Self::refresh_governed_metadata(&actors, &mut entry);
                    if let Err(error) = persist_entry_projection(persistence.as_ref(), manager.as_ref(), &mut entry).await {
                        if matches!(error, TaskError::Conflict) {
                            first_snapshot = true;
                            continue;
                        }
                        return Err(anyhow::anyhow!("A2A durable completion projection failed: {error}"));
                    }
                    if settled && entry.held_close.is_some() && !closing {
                        // Cancellation won the durable CAS after our first read.
                        // Our retained observer can still close this mailbox.
                        first_snapshot = true;
                        continue;
                    }
                    if settled {
                        // Mailbox completion is distinct from producer settlement.
                        // Wake exact-task waiters only after consuming and projecting it.
                        manager.notify_committed_work();
                        return Ok(());
                    }
                }
                }.await;
                // Cancellation or another observation failure must not close a
                // still-live actor completion merely because its observer exits.
                if let Some(original) = actor_completion.take() {
                    let mut entry = entry_handle.lock().await;
                    if entry.run_id == observed_run && entry.dispatch_attempt == observed_attempt
                        && let Some(turn) = entry.turn.as_mut()
                        && Some(turn.run_id.as_str()) == observed_run.as_deref()
                    {
                        turn.completion = original;
                    }
                }
                drop(completion_sender);
                outcome
            }).is_err() {
                scope.record_unresolved_effect("a2a-durable-projection:scope-admission-closed");
            }
        }
        if entry.dispatch_attempt.is_some() {
            // Admission can lose on another host after our enqueue. Return the
            // authoritative snapshot, never this contender's mailbox error.
            let (id, digest) = reservation.as_ref().ok_or(TaskError::Conflict)?;
            drop(entry);
            return self.initial_snapshot(owner, agent_id, id, digest).await;
        }
        self.persist_projection(&mut entry).await?;
        Ok(entry.task.clone())
    }

    async fn entry(
        &self,
        owner: &ActorOwner,
        agent_id: &str,
        task_id: &str,
    ) -> Result<Arc<Mutex<Entry>>, TaskError> {
        self.bindings
            .lock()
            .await
            .tasks
            .get(&(owner.clone(), agent_id.to_owned(), task_id.to_owned()))
            .cloned()
            .ok_or(TaskError::NotFound)
    }

    /// A queued contender on this process may have lost at dequeue to another
    /// host. Only the winning mailbox may continue its live conversation.
    async fn local_dispatch_entry(&self, owner: &ActorOwner, record: &A2aBinding) -> Option<Arc<Mutex<Entry>>> {
        let entry = self.entry(owner, &record.agent_id, &record.task_id).await.ok()?;
        let local = {
            let locked = entry.lock().await;
            locked.run_id.as_deref() == Some(record.run_id.as_str()) && locked.owns_dispatch(record)
        };
        local.then_some(entry)
    }

    pub async fn get(
        &self,
        owner: &ActorOwner,
        agent_id: &str,
        task_id: &str,
    ) -> Result<Task, TaskError> {
        if self.actors.persistence().map_err(TaskError::Host)?.supports_durable_a2a_bindings() {
            return self.get_durable(owner, agent_id, task_id).await;
        }
        self.get_local(owner, agent_id, task_id).await
    }

    async fn get_local(
        &self, owner: &ActorOwner, agent_id: &str, task_id: &str,
    ) -> Result<Task, TaskError> {
        let entry = self.entry(owner, agent_id, task_id).await?;
        let mut entry = entry.lock().await;
        entry.refresh();
        Self::refresh_governed_metadata(&self.actors, &mut entry);
        self.persist_projection(&mut entry).await?;
        Ok(entry.task.clone())
    }

    pub async fn cancel(
        &self,
        owner: &ActorOwner,
        agent_id: &str,
        task_id: &str,
    ) -> Result<Task, TaskError> {
        let store = self.actors.persistence().map_err(TaskError::Host)?;
        if store.supports_durable_a2a_bindings() {
            let record = store.load_a2a_binding(&durable_owner(owner)?, agent_id, task_id)
                .await.map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
            // A governed legacy peer also uses cancel to close an idle mailbox
            // after completion. Preserve the actual terminal result and fence
            // same-task sends before acknowledging the close.
            if record.legacy && record.context_closed() {
                if record.task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) == Some(&serde_json::Value::Bool(true)) {
                    return Ok(record.task);
                }
                let entry = self.entry(owner, agent_id, task_id).await.map_err(|_| TaskError::Conflict)?;
                let mut entry = entry.lock().await;
                if entry.run_id.as_deref() != Some(record.run_id.as_str()) { return Err(TaskError::Conflict); }
                let mut closed = record.clone();
                closed.revision = closed.revision.checked_add(1).ok_or(TaskError::Conflict)?;
                closed.cancellation_requested = true;
                if !store.compare_and_swap_a2a_binding(&record, &closed).await.map_err(TaskError::Host)? {
                    return Err(TaskError::Conflict);
                }
                entry.closed = true;
                entry.actor.stop().await.map_err(TaskError::Host)?;
                entry.refresh();
                entry.task.metadata.insert(UAR_CLEANUP_CLOSED_METADATA.into(), serde_json::json!(true));
                Self::refresh_governed_metadata(&self.actors, &mut entry);
                self.persist_projection(&mut entry).await?;
                return Ok(entry.task.clone());
            }
            return self.cancel_observed(owner, agent_id, task_id, &record.run_id).await;
        }
        let entry = self.entry(owner, agent_id, task_id).await?;
        // Serialize settlement and its projection together. A delayed failed
        // attempt must not overwrite a newer successful cancellation receipt.
        let mut entry = entry.lock().await;
        entry.refresh();
        Self::refresh_governed_metadata(&self.actors, &mut entry);
        if entry.closed && entry.turn.is_none() && !entry.cleanup_pending {
            return Err(TaskError::Conflict);
        }
        entry.closed = true;
        entry.cleanup_pending = true;
        // If this waiter disappears during stop, subsequent reads must expose
        // the outstanding settlement rather than only the execution outcome.
        entry
            .task
            .metadata
            .insert("cleanup_unconfirmed".into(), serde_json::json!(true));
        // The registry, not this HTTP/gRPC future, retains the actor join.
        let stopped = entry.actor.stop().await;
        entry.refresh();
        if let Err(error) = stopped {
            entry.task.status.state = TaskState::Failed;
            entry
                .task
                .metadata
                .insert("cleanup_unconfirmed".into(), serde_json::json!(true));
            return Err(TaskError::Host(error));
        }
        entry.cleanup_pending = false;
        entry.task.metadata.remove("cleanup_unconfirmed");
        entry
            .task
            .metadata
            .insert(UAR_CLEANUP_CLOSED_METADATA.into(), serde_json::json!(true));
        Self::refresh_governed_metadata(&self.actors, &mut entry);
        self.persist_projection(&mut entry).await?;
        Ok(entry.task.clone())
    }
}

fn durable_owner(owner: &ActorOwner) -> Result<String, TaskError> {
    owner.credential_principal().map(|principal| principal.storage_key())
        .ok_or(TaskError::Invalid("verified complete credential principal required"))
}

fn client_tool_rejection(error: &anyhow::Error, message: &'static str) -> TaskError {
    if error.is::<crate::uar::rag::authority::KnowledgeBlocked>() {
        TaskError::Invalid(error.downcast_ref::<PublicReadRefusal>().copied()
            .unwrap_or(PublicReadRefusal::KnowledgeBlocked).code())
    } else {
        TaskError::Invalid(message)
    }
}

impl A2AThreadService {
    async fn persist_projection(&self, entry: &mut Entry) -> Result<(), TaskError> {
        persist_entry_projection(self.actors.persistence().map_err(TaskError::Host)?.as_ref(), self.actors.run_manager().as_ref(), entry).await
    }

    /// A v1 request reserves durable correlation before the existing actor owns
    /// its mailbox turn. A retried message cannot enqueue a second invocation.
    pub(crate) async fn send_durable(
        &self, owner: &ActorOwner, user: &crate::uar::security::claims::UserContext,
        instance: Option<&str>, agent: &str,
        params: MessageSendParams, message_id: &str, capture: AuthenticatedCredentialCapture,
    ) -> Result<Task, TaskError> {
        use sha2::{Digest, Sha256};
        let caller_tools = super::client_tools::ClientToolsExtension::parse(&params.metadata)
            .map_err(TaskError::Invalid)?;
        if caller_tools.as_ref().is_some_and(|extension| extension.history.iter().any(|message| message["role"] == "tool"))
            && (params.task_id.is_none() || params.context_id.is_none()) {
            return Err(TaskError::Invalid("Caller-tool results require the exact taskId and contextId"));
        }
        if caller_tools.is_some() && params.metadata.contains_key("uar.approval") {
            return Err(TaskError::Invalid("Caller-tool results and approval decisions require separate messages"));
        }
        if params.metadata.contains_key("uar.approval") && params.task_id.is_none() {
            return Err(TaskError::Invalid("Approval requires its existing taskId"));
        }
        let owner_key = durable_owner(owner)?;
        let persistence = self.actors.persistence().map_err(TaskError::Host)?;
        if !persistence.supports_durable_a2a_bindings() {
            return Err(TaskError::Host(anyhow::anyhow!("Durable A2A correlation unavailable")));
        }
        let mut request = serde_json::json!({
            "message": params.message, "context": params.context_id,
            "metadata": params.metadata, "message_id": message_id,
        });
        let hash = |value: &serde_json::Value| -> Result<String, TaskError> {
            let bytes = serde_json::to_vec(value).map_err(|error| TaskError::Host(error.into()))?;
            Ok(Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect())
        };
        let historic_digest = hash(&request)?;
        request.sort_all_objects();
        let mut digest = format!("v2:{}", hash(&request)?);
        let mut authorized_predecessor = None;
        let id = params.task_id.clone().unwrap_or_else(|| format!("a2a-{}",
            super::durable::A2aBinding::storage_key_for(&owner_key, agent, message_id)));
        if let Some(record) = persistence.load_a2a_binding(&owner_key, agent, &id).await.map_err(TaskError::Host)? {
            if record.legacy { return Err(TaskError::Conflict); }
            if params.task_id.is_some() { self.authorize_task_output(user, agent, &record.task, &mut None).await?; }
            if params.task_id.is_none() && let Some(initial) = &record.initial_admission
                && initial.run_id != record.run_id {
                let original_digest = if initial.dispatch == A2aDispatch::ObservedHistorical { &historic_digest } else { &digest };
                if &initial.request_digest == original_digest { return self.initial_snapshot(owner, agent, &id, original_digest).await; }
                return Err(TaskError::Invalid("messageId already identifies a different message"));
            }
            if record.request_digest == historic_digest { digest = historic_digest; }
            if params.metadata.contains_key("uar.approval") {
                return self.decide_durable(owner, user, agent, record, params, digest, capture).await;
            }
            if record.request_digest == digest {
                if params.task_id.is_some() {
                    return self.get_durable(owner, agent, &id).await;
                }
                if record.cancellation_requested || !record.unclaimed() {
                    return self.initial_snapshot(owner, agent, &id, &digest).await;
                }
                // Re-admit this unclaimed initial intent through the same
                // guardrails, fresh caller-tools policy and contract checks.
            } else {
                if params.task_id.is_none() {
                    return Err(TaskError::Invalid("messageId already identifies a different message"));
                }
                if caller_tools.is_some() {
                    let current = persistence.load_a2a_binding(&owner_key, agent, &id).await
                        .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
                    return self.resume_client_tools(owner, user, instance, agent, current, params, digest, capture).await;
                }
                let task = self.get_durable(owner, agent, &id).await?;
                if task.status.state != TaskState::InputRequired {
                    let current = persistence.load_a2a_binding(&owner_key, agent, &id).await
                        .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
                    return self.accepted_continuation(owner, agent, current, &digest).await;
                }
                let current = persistence.load_a2a_binding(&owner_key, agent, &id).await
                    .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
                if current.run_id != record.run_id || current.cancellation_requested || current.task.status.state != TaskState::InputRequired {
                    return self.accepted_continuation(owner, agent, current, &digest).await;
                }
                let record = current;
                if self.local_dispatch_entry(owner, &record).await.is_none() {
                    return self.resume_durable(owner, user, agent, record, params, digest, capture, None).await;
                }
                authorized_predecessor = Some((record.run_id, record.revision));
            }
        } else if params.task_id.is_some() {
            return Err(TaskError::NotFound);
        }
        if params.task_id.is_none() && let Some(context) = &params.context_id {
            // A previous process can commit its terminal root before its
            // projection observer runs. Reconcile that receipt before the
            // atomic context-slot reservation; never release an uncertain run.
            for record in persistence.list_a2a_bindings(&owner_key, agent).await.map_err(TaskError::Host)? {
                if record.task_id != id && record.context_id == *context && !record.context_closed() {
                    self.get_durable(owner, agent, &record.task_id).await?;
                }
            }
        }
        let prepared = if let Some(extension) = caller_tools {
            let input = extension.into_input();
            match crate::uar::api::client_tools::prepare(self.actors.run_manager().as_ref(), persistence.as_ref(), user, agent, &input)
                .await.map_err(|error| client_tool_rejection(&error, "Caller-tool history conflicts with durable evidence"))? {
                crate::uar::api::client_tools::ClientToolPreparation::Fresh(input) => Some(input),
                _ => return Err(TaskError::Invalid("Caller-tool results require their existing task")),
            }
        } else { None };
        self.send_internal(owner, Some(user), instance, agent, params, capture, Some((id, digest)), prepared, authorized_predecessor).await
    }

    async fn resume_client_tools(
        &self, owner: &ActorOwner, user: &crate::uar::security::claims::UserContext, instance: Option<&str>, agent: &str,
        mut record: super::durable::A2aBinding, mut params: MessageSendParams, digest: String,
        capture: AuthenticatedCredentialCapture,
    ) -> Result<Task, TaskError> {
        use crate::uar::api::client_tools::{self, ClientToolPreparation};
        if params.context_id.as_deref() != Some(record.context_id.as_str()) {
            return Err(TaskError::Invalid("Caller-tool continuation requires its exact task and context"));
        }
        if params.message.role != Role::User { return Err(TaskError::Invalid("Caller-tool results require a user message")); }
        let contract = params.metadata.get(UAR_DELEGATION_CONTRACT_METADATA)
            .map(|value| serde_json::from_value::<UarDelegationContract>(value.clone()))
            .transpose().map_err(|_| TaskError::Invalid("UAR delegation contract is malformed"))?;
        if contract != record.contract { return Err(TaskError::Invalid("Continuation requires its current peer delegation contract")); }
        if let Some(contract) = &contract {
            contract.validate().map_err(|_| TaskError::Invalid("UAR delegation contract is invalid"))?;
            if contract.owner_id != owner.user_id() || instance != Some(contract.source_instance_id.as_str())
                || self.instance_id.as_deref() != Some(contract.target_instance_id.as_str())
                || contract.target_agent_id != agent {
                return Err(TaskError::Invalid("Continuation delegation does not match the authenticated peer"));
            }
        }
        let input = super::client_tools::ClientToolsExtension::parse(&params.metadata)
            .map_err(TaskError::Invalid)?.ok_or(TaskError::Invalid("Caller-tools extension required"))?.into_input();
        let call_id = input.history.last().and_then(|message| message.get("tool_call_id"))
            .and_then(serde_json::Value::as_str).ok_or(TaskError::Invalid("Caller-tool results required"))?;
        let batch_id = client_tools::batch_id_from_call_id(call_id)
            .map_err(|_| TaskError::Invalid("Invalid caller-tool call identity"))?;
        let persistence = self.actors.persistence().map_err(TaskError::Host)?;
        let tenant = owner.tenant_id();
        let batch = persistence.load_client_tool_continuation(&record.owner_key, tenant, agent, &batch_id)
            .await.map_err(TaskError::Host)?.ok_or(TaskError::Conflict)?;
        if batch.batch_id != batch_id { return Err(TaskError::Invalid("Caller-tool batch does not belong to this task turn")); }
        let session_id = format!("a2a-context-{}", super::durable::A2aBinding::storage_key_for(
            &record.owner_key, agent, &record.context_id));
        if batch.session_id.as_deref() != Some(session_id.as_str()) {
            return Err(TaskError::Invalid("Caller-tool batch belongs to another context session"));
        }
        if batch.state != crate::uar::persistence::client_tools::ClientToolContinuationState::Completed {
            if record.cancellation_requested { return Err(TaskError::Conflict); }
            if batch.source_run_id != record.run_id { return Err(TaskError::Conflict); }
            let task = self.get_durable(owner, agent, &record.task_id).await?;
            if task.status.state != TaskState::InputRequired { return Err(TaskError::Conflict); }
            let current = persistence.load_a2a_binding(&record.owner_key, agent, &record.task_id).await
                .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
            if current.run_id != record.run_id || current.cancellation_requested || current.task.status.state != TaskState::InputRequired {
                return self.accepted_continuation(owner, agent, current, &digest).await;
            }
            record = current;
            if let Some(entry) = self.local_dispatch_entry(owner, &record).await {
                let mut entry = entry.lock().await;
                entry.refresh();
                if entry.closed || entry.turn.is_some() { return Err(TaskError::Conflict); }
            }
            self.actors.run_manager().resolve_registered_agent(agent).await.map_err(|error| TaskError::Host(error.into()))?;
        }
        let preparation = client_tools::prepare(self.actors.run_manager().as_ref(), persistence.as_ref(), user, agent, &input)
            .await.map_err(|error| client_tool_rejection(&error, "Caller-tool continuation conflicts with its durable batch"))?;
        let (input, claim) = match preparation {
            ClientToolPreparation::Continue { input, claim } => (input, claim),
            ClientToolPreparation::Replay { response, knowledge_runs, .. } => {
                let task: Task = serde_json::from_value(response).map_err(|error| TaskError::Host(error.into()))?;
                if task.id != record.task_id || task.context_id.as_deref() != Some(record.context_id.as_str()) {
                    return Err(TaskError::Invalid("Caller-tool replay belongs to another task"));
                }
                let manager = self.actors.run_manager();
                let _lease = tokio::time::timeout(manager.knowledge_handoff_timeout(),
                    crate::uar::api::run_events::checked_retained_knowledge(manager, user, &knowledge_runs))
                    .await.map_err(|_| TaskError::Invalid(KnowledgeBlocked::CODE))?
                    .map_err(|reason| TaskError::Invalid(reason.code()))?;
                return Ok(task);
            },
            ClientToolPreparation::Fresh(_) => return Err(TaskError::Invalid("Caller-tool results required")),
        };
        if self.local_dispatch_entry(owner, &record).await.is_none() {
            let mut bindings = self.bindings.lock().await;
            let key = (owner.clone(), agent.to_owned(), record.task_id.clone());
            if let Some(old) = bindings.tasks.get(&key) {
                let old = old.lock().await;
                if old.run_id.as_deref() != Some(record.run_id.as_str()) || old.owns_dispatch(&record) {
                    return Err(TaskError::Conflict);
                }
                old.actor.stop().await.map_err(TaskError::Host)?;
            }
            let actor = self.actors.spawn_a2a_session(owner, &record.task_id, agent, &record.context_id, record.contract.as_ref(), None)
                .await.map_err(TaskError::Host)?;
            let entry = Arc::new(Mutex::new(Entry { tenant_id: owner.tenant_id().map(str::to_owned), local_prior_runs: Vec::new(), actor, durable: Some(record.clone()), dispatch_attempt: None,
                task: record.task.clone(), turn: None, closed: false, cleanup_pending: false, held_close: None, observer: None,
                contract: record.contract.clone(), run_id: Some(record.run_id.clone()),
                accounted_run_id: None, usage: UarUsageReceipt::default() }));
            bindings.tasks.insert(key, entry);
        }
        // The common service has already restored the host transcript and claimed
        // the exact complete batch. This is a fresh root in the same A2A context.
        if !params.message.parts.iter().any(|part| matches!(part, Part::Text { text } if !text.trim().is_empty())) {
            params.message.parts = vec![Part::text("Continue with caller-tool results")];
        }
        let authorized = (record.run_id, record.revision);
        let task = self.send_internal(owner, Some(user), instance, agent, params, capture, Some((record.task_id, digest)), Some(input), Some(authorized)).await?;
        let result_run = task.metadata.get("run_id").and_then(serde_json::Value::as_str)
            .ok_or(TaskError::Conflict)?;
        client_tools::complete(persistence.as_ref(), &claim, result_run, serde_json::to_value(&task)
            .map_err(|error| TaskError::Host(error.into()))?, Vec::new()).await.map_err(TaskError::Host)?;
        Ok(task)
    }

    async fn accepted_continuation(&self, owner: &ActorOwner, agent: &str, current: A2aBinding, digest: &str) -> Result<Task, TaskError> {
        if current.request_digest != digest { return Err(TaskError::Conflict); }
        match self.get_durable(owner, agent, &current.task_id).await {
            Ok(task) if task.metadata.get("run_id").and_then(serde_json::Value::as_str) != Some(current.run_id.as_str()) => Ok(current.task),
            Err(TaskError::Conflict) => Ok(current.task),
            result => result,
        }
    }

    /// A concurrent observer can win the projection CAS while this exact
    /// initial retry is reading. Return the winner's evidence without writing.
    async fn initial_snapshot(&self, owner: &ActorOwner, agent: &str, id: &str, digest: &str) -> Result<Task, TaskError> {
        let projected = match self.get_durable(owner, agent, id).await {
            Ok(task) => Some(task),
            Err(TaskError::Conflict) => None,
            Err(error) => return Err(error),
        };
        let store = self.actors.persistence().map_err(TaskError::Host)?;
        let record = store.load_a2a_binding(&durable_owner(owner)?, agent, id).await
            .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
        if record.legacy || record.initial_digest() != digest { return Err(TaskError::Conflict); }
        let original = record.initial_admission.as_ref().map(|initial| initial.run_id.clone());
        let mut task = if let Some(task) = projected { task } else if record.unclaimed() {
            self.pending_snapshot(owner, record).await
        } else {
            let mut task = project_durable(store.as_ref(), self.actors.run_manager(), owner, agent, record.clone()).await?;
            Self::attach_claim_evidence(store.as_ref(), owner, &record, &mut task).await?;
            task
        };
        if let Some(run) = original {
            task.metadata.insert("uar.initial_run_id".into(), serde_json::json!(run));
        }
        Ok(task)
    }

    async fn pending_snapshot(&self, owner: &ActorOwner, record: A2aBinding) -> Task {
        let queued = match self.entry(owner, &record.agent_id, &record.task_id).await {
            Ok(entry) => {
                let entry = entry.lock().await;
                entry.run_id.as_deref() == Some(record.run_id.as_str()) && entry.turn.is_some()
            }
            Err(_) => false,
        };
        let mut task = record.task;
        if !queued && !record.cancellation_requested {
            task.metadata.insert("execution_unconfirmed".into(), serde_json::json!(true));
        }
        task.metadata.insert("uar.recovery_state".into(), serde_json::json!(
            if record.cancellation_requested && task.cleanup_unconfirmed() { "cancellation_before_claim_cleanup_unconfirmed" }
            else if record.cancellation_requested { "cancelled_before_claim" } else { "accepted_awaiting_claim" }));
        task
    }

    /// Recover task identity through an exact full-principal binding, then read
    /// the already committed run. A process ID is never takeover authority.
    pub(crate) async fn get_durable(&self, owner: &ActorOwner, agent: &str, id: &str) -> Result<Task, TaskError> {
        let persistence = self.actors.persistence().map_err(TaskError::Host)?;
        let mut record = persistence.load_a2a_binding(&durable_owner(owner)?, agent, id)
            .await.map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
        if record.unclaimed() { return Ok(self.pending_snapshot(owner, record).await); }
        if record.cancellation_requested && !record.context_closed() {
            if let Some(reconciled) = persistence.reconcile_a2a_cancellation(
                &record.owner_key, owner.user_id(), &owner.presentation_owner_key(), agent, id)
                .await.map_err(TaskError::Host)? { record = reconciled; }
        }
        let local = self.local_dispatch_entry(owner, &record).await.is_some();
        let mut task = if local && !record.context_closed() { self.get_local(owner, agent, id).await? }
            else { project_durable(persistence.as_ref(), self.actors.run_manager(), owner, agent, record.clone()).await? };
        let mut pending_approval = false;
        if let Some(state) = &self.run_api {
            let (_, views) = state.manager.approval_records_for_owner(owner, &record.run_id, None).await.map_err(TaskError::Host)?;
            let pending = views.iter().any(|view| view.record.state == crate::uar::persistence::approval_decisions::ApprovalState::Pending
                && (view.resolvable || view.recovery_available));
            if views.iter().any(|view| view.record.state == crate::uar::persistence::approval_decisions::ApprovalState::Denied) {
                task.metadata.insert("uar_denied".into(), serde_json::json!(true));
            }
            if pending && !record.cancellation_requested && !record.settled_projection() {
                pending_approval = true;
                task.status.state = TaskState::InputRequired;
            }
            task.metadata.insert("uar.approvals".into(), serde_json::to_value(views).map_err(|error| TaskError::Host(error.into()))?);
        }
        if local && !record.context_closed() {
            // Serialize approval metadata with mailbox projection and new-turn
            // admission. An out-of-lock projection otherwise leaves Entry's
            // expected revision stale and can race the caller-tool claim.
            let entry = self.entry(owner, agent, id).await?;
            let mut entry = entry.lock().await;
            if entry.run_id.as_deref() != Some(record.run_id.as_str()) || !entry.owns_dispatch(&record) {
                return Err(TaskError::Conflict);
            }
            entry.refresh();
            if let Some(approvals) = task.metadata.get("uar.approvals") {
                entry.task.metadata.insert("uar.approvals".into(), approvals.clone());
            }
            if let Some(denied) = task.metadata.get("uar_denied") {
                entry.task.metadata.insert("uar_denied".into(), denied.clone());
            }
            // Pending approval is a distinct live interaction from a completed
            // caller-tool handoff; retain its existing projection semantics.
            if pending_approval {
                entry.task.status.state = TaskState::InputRequired;
            }
            Self::refresh_governed_metadata(&self.actors, &mut entry);
            self.persist_projection(&mut entry).await?;
            let mut task = entry.task.clone();
            Self::include_initial_run(&record, &mut task);
            return Ok(task);
        }
        // The local get already projects caller-tool handoff after consuming
        // the mailbox completion. Do not override its still-working snapshot
        // merely because the execution producer has finished first.
        if !local && !record.settled_projection() && !record.cancellation_requested && persistence.supports_durable_client_tools()
            && let Some(batch) = persistence.load_client_tool_continuation_for_run(
                &record.owner_key, owner.tenant_id(), agent, &record.run_id,
            ).await.map_err(TaskError::Host)?
            && batch.state == crate::uar::persistence::client_tools::ClientToolContinuationState::Pending {
            project_settled_client_tools(&mut task, self.actors.run_manager().as_ref(), persistence.as_ref(), &record.run_id, &batch).await?;
        }
        let current = persistence.load_a2a_binding(&record.owner_key, agent, id).await.map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
        if current.revision != record.revision || current.run_id != record.run_id {
            // A concurrent native receipt, cancel intent or new turn owns the newer row.
            return Err(TaskError::Conflict);
        }
        if serde_json::to_value(&task).map_err(|error| TaskError::Host(error.into()))?
            != serde_json::to_value(&current.task).map_err(|error| TaskError::Host(error.into()))? {
            let mut after = current.clone();
            after.revision = after.revision.checked_add(1).ok_or(TaskError::Conflict)?;
            after.task = task.clone();
            // Unattributed prior totals remain the next native producer's
            // accounting base. Do not expose them as this run's terminal usage.
            if after.contract.is_some() && after.usage_run_id.as_deref() != Some(after.run_id.as_str())
                && let Some(prior) = current.task.metadata.get(UAR_USAGE_METADATA) {
                after.task.metadata.insert(UAR_USAGE_METADATA.into(), prior.clone());
            }
            // A lost CAS means another host projection or continuation won.
            // It never authorizes releasing the newer run's context slot.
            if !persistence.compare_and_swap_a2a_binding(&current, &after).await.map_err(TaskError::Host)? {
                return Err(TaskError::Conflict);
            }
        }
        if !local {
            Self::attach_claim_evidence(persistence.as_ref(), owner, &record, &mut task).await?;
        }
        Self::include_initial_run(&record, &mut task);
        Ok(task)
    }

    fn include_initial_run(record: &A2aBinding, task: &mut Task) {
        if let Some(initial) = &record.initial_admission && initial.run_id != record.run_id {
            task.metadata.insert("uar.initial_run_id".into(), serde_json::json!(initial.run_id));
        }
    }

    async fn attach_claim_evidence(
        persistence: &dyn crate::uar::persistence::PersistenceLayer, owner: &ActorOwner,
        record: &A2aBinding, task: &mut Task,
    ) -> Result<(), TaskError> {
        if matches!(record.dispatch(), Some(A2aDispatch::Claimed { .. })) {
            let receipts = if persistence.supports_durable_tool_receipts() {
                persistence.list_canonical_tool_receipts(owner.user_id(), &record.run_id).await.map_err(TaskError::Host)?
            } else { Vec::new() };
            let evidence = receipts.iter().filter(|receipt| receipt.owner_id == owner.user_id()
                && receipt.principal_key.as_deref() == Some(record.owner_key.as_str())
                && receipt.run_id == record.run_id).map(|receipt| serde_json::json!({
                    "call_id": receipt.call_id, "sequence": receipt.sequence,
                    "result_sha256": receipt.typed_value_sha256, "completeness": receipt.completeness,
                    "outcome": receipt.outcome,
                })).collect::<Vec<_>>();
            if !evidence.is_empty() {
                task.metadata.insert("uar.effect_receipts".into(), serde_json::Value::Array(evidence));
            }
            if task.metadata.get("execution_unconfirmed") == Some(&serde_json::Value::Bool(true)) {
                task.metadata.insert("uar.recovery_state".into(), serde_json::json!("claimed_execution_unconfirmed"));
            }
        }
        Ok(())
    }

    /// Produce task snapshots from retained event notifications. Registration
    /// precedes producer execution; receiver EOF and lifecycle cancellation
    /// settle the producer without claiming the remote task was canceled.
    pub(crate) async fn subscribe_durable(
        self: &Arc<Self>, owner: &ActorOwner, agent: &str, initial: &Task,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Task, TaskError>>, TaskError> {
        let manager = Arc::clone(self.actors.run_manager());
        let run_id = initial.metadata.get("run_id").and_then(serde_json::Value::as_str).map(str::to_owned);
        let mut registrations = manager.subscribe_run_registrations();
        let mut committed_work = manager.subscribe_committed_work();
        let mut run_events = match run_id.as_deref() {
            Some(run_id) => manager.subscribe(run_id).await,
            None => None,
        };
        let scope = manager.lifecycle_scope();
        let cancellation = scope.cancellation_token();
        let service = Arc::clone(self);
        let owner = owner.clone();
        let agent = agent.to_owned();
        let id = initial.id.clone();
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        scope.spawn(format!("a2a-stream:{id}"), async move {
            let mut previous = None;
            loop {
                if cancellation.is_cancelled() || sender.is_closed() { return Ok(()); }
                // This projection can commit a durable CAS. Retain its result
                // through cancellation rather than abandoning an accepted write.
                let task = match service.get_durable(&owner, &agent, &id).await {
                    Ok(task) => task,
                    Err(error) => { let _ = sender.try_send(Err(error)); return Ok(()); }
                };
                let active = matches!(task.status.state, TaskState::Submitted | TaskState::Working)
                    && task.metadata.get("execution_unconfirmed") != Some(&serde_json::Value::Bool(true));
                let snapshot = serde_json::to_value(&task)?;
                if previous.as_ref() != Some(&snapshot) {
                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return Ok(()),
                        result = sender.send(Ok(task)) => if result.is_err() { return Ok(()); },
                    }
                    previous = Some(snapshot);
                }
                if !active { return Ok(()); }
                if run_events.is_none() && let Some(run_id) = run_id.as_deref() {
                    run_events = manager.subscribe(run_id).await;
                }
                let event = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => {
                        let _ = sender.try_send(Err(TaskError::Conflict));
                        return Ok(());
                    },
                    () = sender.closed() => return Ok(()),
                    event = async {
                        match &mut run_events {
                            Some(events) => events.recv().await.map(|_| ()),
                            None => std::future::pending::<Result<(), tokio::sync::broadcast::error::RecvError>>().await,
                        }
                    } => event.map_err(|_| TaskError::Conflict),
                    changed = registrations.changed() => changed.map_err(|_| TaskError::Conflict),
                    changed = committed_work.changed() => changed.map_err(|_| TaskError::Conflict),
                };
                if let Err(error) = event {
                    // Lag is loss of event continuity, never successful stop.
                    let _ = sender.try_send(Err(error));
                    return Ok(());
                }
            }
        }).map_err(|error| TaskError::Host(error.into()))?;
        Ok(receiver)
    }

    /// Wait for a durable task through retained run and committed-work events.
    /// The task row remains authoritative; each wakeup causes one fresh read.
    /// A receiver is installed before that read, so a transition racing setup
    /// leaves a retained event or changed generation instead of requiring a
    /// fixed-rate status poll.
    pub(crate) async fn wait_durable_until_settled(
        &self,
        owner: &ActorOwner,
        agent: &str,
        id: &str,
        initial: &Task,
    ) -> Result<Task, TaskError> {
        let manager = Arc::clone(self.actors.run_manager());
        let run_id = initial
            .metadata
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let mut registrations = manager.subscribe_run_registrations();
        let mut committed_work = manager.subscribe_committed_work();
        let mut run_events = match run_id.as_deref() {
            Some(run_id) => manager.subscribe(run_id).await,
            None => None,
        };
        loop {
            let task = self.get_durable(owner, agent, id).await?;
            let active = matches!(task.status.state, TaskState::Submitted | TaskState::Working)
                && task.metadata.get("execution_unconfirmed")
                    != Some(&serde_json::Value::Bool(true));
            if !active {
                return Ok(task);
            }
            if run_events.is_none() && let Some(run_id) = run_id.as_deref() {
                run_events = manager.subscribe(run_id).await;
            }
            tokio::select! {
                event = async {
                    match &mut run_events {
                        Some(events) => events.recv().await.map(|_| ()),
                        None => std::future::pending::<Result<(), tokio::sync::broadcast::error::RecvError>>().await,
                    }
                } => match event {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Err(TaskError::Conflict),
                },
                changed = registrations.changed() => {
                    if changed.is_err() { return Err(TaskError::Conflict); }
                },
                changed = committed_work.changed() => {
                    if changed.is_err() {
                        return Err(TaskError::Conflict);
                    }
                },
            }
        }
    }

    pub(crate) async fn cancel_durable(&self, owner: &ActorOwner, agent: &str, id: &str) -> Result<Task, TaskError> {
        let persistence = self.actors.persistence().map_err(TaskError::Host)?;
        let record = persistence.load_a2a_binding(&durable_owner(owner)?, agent, id)
            .await.map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
        self.cancel_observed(owner, agent, id, &record.run_id).await
    }

    async fn cancel_observed(
        &self, owner: &ActorOwner, agent: &str, id: &str, observed_run: &str,
    ) -> Result<Task, TaskError> {
        let persistence = self.actors.persistence().map_err(TaskError::Host)?;
        let task = self.get_durable(owner, agent, id).await?;
        let record = persistence.load_a2a_binding(&durable_owner(owner)?, agent, id)
            .await.map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
        // A reused public task ID cannot redirect an old cancel to its successor.
        // Legacy Submitted is reserved but has no published mailbox yet. The
        // expected-row CAS keeps this check atomic with recording the intent.
        if record.run_id == observed_run && record.unclaimed() && record.cancellation_requested && record.settled_projection() {
            return Ok(self.pending_snapshot(owner, record).await);
        }
        if record.run_id != observed_run || record.context_closed()
            || (record.legacy && record.task.status.state == TaskState::Submitted)
            || task.metadata.get("run_id").and_then(serde_json::Value::as_str) != Some(observed_run)
            || matches!(task.status.state, TaskState::Completed | TaskState::Canceled | TaskState::Failed) {
            return Err(TaskError::Conflict);
        }
        let mut next = record.clone();
        next.revision = next.revision.checked_add(1).ok_or(TaskError::Conflict)?;
        next.cancellation_requested = true;
        if record.unclaimed() {
            // Fence every contender even when this host has no mailbox to join.
            let governed = record.contract.is_some();
            next.task.status = TaskStatus { state: if governed { TaskState::Working } else { TaskState::Canceled }, message: None,
                timestamp: Some(chrono::Utc::now().to_rfc3339()) };
            if governed {
                next.task.metadata.insert("cleanup_unconfirmed".into(), serde_json::json!(true));
                next.task.metadata.insert("execution_unconfirmed".into(), serde_json::json!(true));
            }
            if !record.cancellation_requested && !persistence.compare_and_swap_a2a_binding(&record, &next).await.map_err(TaskError::Host)? {
                return Err(TaskError::Conflict);
            }
            self.actors.run_manager().notify_committed_work();
            if governed { return Err(TaskError::Conflict); }
            return Ok(self.pending_snapshot(owner, next).await);
        }
        if !persistence.compare_and_swap_a2a_binding(&record, &next).await.map_err(TaskError::Host)? {
            return Err(TaskError::Conflict);
        }
        self.actors.run_manager().notify_committed_work();
        // The owning completion observer consumes this durable intent and joins
        // the exact actor. A disconnected caller does not retract cancellation.
        // A nonlocal producer without a completed exclusion receipt remains a
        // pending intent; do not hold an HTTP request indefinitely or claim join.
        let manager = Arc::clone(self.actors.run_manager());
        manager.cancel_run_for_owner(owner, &record.run_id).await;
        let mut run_events = manager.subscribe(&record.run_id).await;
        let mut committed_work = manager.subscribe_committed_work();
        let cancelled_and_closed = |task: &Task| {
            task.status.state == TaskState::Canceled
                && !task.cleanup_unconfirmed()
                && (record.contract.is_none()
                    || task.metadata.get(UAR_CLEANUP_CLOSED_METADATA)
                        == Some(&serde_json::Value::Bool(true)))
        };
        loop {
            let (local_actor, pending_close) = match self.entry(owner, agent, id).await {
                Ok(entry) => {
                    let entry = entry.lock().await;
                    let exact = entry.run_id.as_deref() == Some(record.run_id.as_str()) && entry.owns_dispatch(&record);
                    let pending = entry.observer.clone().filter(|lifetime| exact && !lifetime.is_cancelled()
                        && entry.contract.is_some()
                        && entry.task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) != Some(&serde_json::Value::Bool(true)));
                    (exact && entry.turn.is_some(), pending)
                }
                Err(_) => (false, None),
            };
            let local_run = manager.get_run_for_owner(owner, &record.run_id).await.is_some()
                && manager.settled_run_status(&record.run_id).await.is_none();
            // The observer commits its last projection before retiring. Read
            // after sampling the capabilities so that retirement cannot turn
            // a committed cancellation into a conflict on a stale task view.
            let task = self.get_durable(owner, agent, id).await?;
            if cancelled_and_closed(&task) {
                return Ok(task);
            }
            let observing_close = pending_close.is_some();
            match task.status.state {
                TaskState::Completed | TaskState::Failed => return Err(TaskError::Conflict),
                _ if (!local_actor && !local_run && !observing_close)
                    || task.metadata.get("execution_unconfirmed") == Some(&serde_json::Value::Bool(true)) => {
                    return Err(TaskError::Conflict);
                }
                _ => {
                    tokio::select! {
                        () = async {
                            match pending_close {
                                Some(lifetime) => lifetime.cancelled().await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {},
                        event = async {
                            match &mut run_events {
                                Some(events) => events.recv().await.map(|_| ()),
                                None => std::future::pending::<Result<(), tokio::sync::broadcast::error::RecvError>>().await,
                            }
                        } => match event {
                            Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
                            Err(tokio::sync::broadcast::error::RecvError::Closed) if observing_close => {
                                run_events = None;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                let task = self.get_durable(owner, agent, id).await?;
                                return if cancelled_and_closed(&task) { Ok(task) } else { Err(TaskError::Conflict) };
                            }
                        },
                        changed = committed_work.changed() => {
                            if changed.is_err() { return Err(TaskError::Conflict); }
                        },
                    }
                }
            }
        }
    }

    pub(crate) async fn list_durable(&self, owner: &ActorOwner, agent: &str) -> Result<Vec<Task>, TaskError> {
        let records = self.actors.persistence().map_err(TaskError::Host)?
            .list_a2a_bindings(&durable_owner(owner)?, agent).await.map_err(TaskError::Host)?;
        let mut tasks = Vec::with_capacity(records.len());
        for record in records { tasks.push(self.get_durable(owner, agent, &record.task_id).await?); }
        Ok(tasks)
    }
}

/// A durable pending row precedes producer cleanup; it is not yet a handoff.
async fn project_settled_client_tools(
    task: &mut Task, manager: &crate::uar::runtime::manager::RunManager,
    persistence: &dyn crate::uar::persistence::PersistenceLayer, run_id: &str,
    batch: &crate::uar::persistence::client_tools::ClientToolContinuation,
) -> Result<(), TaskError> {
    use crate::uar::domain::runs::RunStatus;
    let status = if manager.get_run(run_id).await.is_some() {
        manager.await_settled_run_status(run_id).await.map_err(TaskError::Host)?
    } else {
        // A cold process has no producer to join. Only the persisted settlement
        // acknowledgment below can establish that a predecessor already joined.
        RunStatus::Done
    };
    match status {
        RunStatus::Done => {
            crate::uar::api::client_tools::confirm_handoff_for_run(manager, persistence,
                &batch.owner_key, batch.tenant_id.as_deref(), &batch.agent_id, run_id)
                .await.map_err(TaskError::Host)?;
            // Mixed turns append hidden host-tool results to the canonical
            // transcript. Only the visible assistant record contains exactly
            // the caller-owned calls that this handoff may disclose.
            let calls = batch.visible_transcript.as_array().and_then(|history| history.last())
                .filter(|message| message.get("role").and_then(serde_json::Value::as_str) == Some("assistant"))
                .and_then(|message| message.get("tool_calls"))
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| TaskError::Host(anyhow::anyhow!("A2A public caller-tool handoff is malformed")))?;
            let ids = calls.iter().map(|call| call.get("id").and_then(serde_json::Value::as_str))
                .collect::<Option<std::collections::BTreeSet<_>>>();
            let expected = batch.pending_call_ids.iter().map(String::as_str).collect::<std::collections::BTreeSet<_>>();
            if ids.as_ref() != Some(&expected) || calls.len() != expected.len() {
                return Err(TaskError::Host(anyhow::anyhow!("A2A public caller-tool handoff IDs do not match the durable batch")));
            }
            task.status.state = TaskState::InputRequired;
            task.metadata.insert(super::client_tools::CLIENT_TOOLS_EXTENSION.into(), serde_json::json!({
                "batch_id": batch.batch_id, "pending_calls": calls,
                "history": batch.visible_transcript, "declarations": batch.client_schemas,
            }));
        }
        RunStatus::Error => {
            task.status.state = TaskState::Failed;
            task.metadata.remove(super::client_tools::CLIENT_TOOLS_EXTENSION);
        }
        RunStatus::Cancelled => {
            task.status.state = TaskState::Canceled;
            task.metadata.remove(super::client_tools::CLIENT_TOOLS_EXTENSION);
        }
        _ => return Err(TaskError::Conflict),
    }
    Ok(())
}

async fn persist_entry_projection(
    persistence: &dyn crate::uar::persistence::PersistenceLayer,
    manager: &crate::uar::runtime::manager::RunManager, entry: &mut Entry,
) -> Result<(), TaskError> {
    let Some(before) = entry.durable.clone() else { return Ok(()); };
    let current = persistence.load_a2a_binding(&before.owner_key, &before.agent_id, &before.task_id)
        .await.map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
    if current.run_id != before.run_id { return Err(TaskError::Conflict); }
    if current.unclaimed() {
        // Every dispatch is fenced. Only a real joined mailbox can add the
        // governed closure and usage evidence to this canceled reservation.
        if current.cancellation_requested && current.contract.is_some() && !current.context_closed()
            && entry.run_id.as_deref() == Some(current.run_id.as_str()) && entry.dispatch_attempt.is_some()
            && entry.task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) == Some(&serde_json::Value::Bool(true)) {
            let mut closed = current.clone();
            closed.revision = closed.revision.checked_add(1).ok_or(TaskError::Conflict)?;
            closed.task.status = TaskStatus { state: TaskState::Canceled, message: None,
                timestamp: Some(chrono::Utc::now().to_rfc3339()) };
            closed.task.metadata.remove("cleanup_unconfirmed");
            closed.task.metadata.remove("execution_unconfirmed");
            closed.task.metadata.insert(UAR_CLEANUP_CLOSED_METADATA.into(), serde_json::json!(true));
            if let Some(ack) = entry.task.metadata.get(UAR_DELEGATION_ACK_METADATA) {
                closed.task.metadata.insert(UAR_DELEGATION_ACK_METADATA.into(), ack.clone());
            }
            closed.retain_governed_usage(manager).map_err(TaskError::Host)?;
            if !persistence.compare_and_swap_a2a_binding(&current, &closed).await.map_err(TaskError::Host)? {
                return Err(TaskError::Conflict);
            }
            entry.task = closed.task.clone();
            entry.durable = Some(closed);
        }
        return Ok(());
    }
    if !entry.owns_dispatch(&current) { return Err(TaskError::Conflict); }
    if current.settled_projection() {
        // Another host may observe terminal native evidence before our
        // mailbox reply. Keep its outcome, history, usage and artifacts.
        let closed_here = entry.task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) == Some(&serde_json::Value::Bool(true));
        entry.task = current.task.clone();
        if closed_here && entry.task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) != Some(&serde_json::Value::Bool(true)) {
            let mut closed = current.clone();
            closed.revision = closed.revision.checked_add(1).ok_or(TaskError::Conflict)?;
            closed.task.metadata.insert(UAR_CLEANUP_CLOSED_METADATA.into(), serde_json::json!(true));
            if !persistence.compare_and_swap_a2a_binding(&current, &closed).await.map_err(TaskError::Host)? {
                return Err(TaskError::Conflict);
            }
            entry.task = closed.task.clone();
            entry.durable = Some(closed);
        } else {
            entry.durable = Some(current);
        }
        return Ok(());
    }
    for artifact in &current.task.artifacts {
        if !entry.task.artifacts.iter().any(|existing| existing.artifact_id == artifact.artifact_id) {
            entry.task.artifacts.push(artifact.clone());
        }
    }
    if current.usage_run_id.as_deref() == Some(current.run_id.as_str()) {
        let usage = current.task.metadata.get(UAR_USAGE_METADATA).ok_or(TaskError::Conflict)?;
        entry.usage = serde_json::from_value(usage.clone()).map_err(|error| TaskError::Host(error.into()))?;
        entry.accounted_run_id = Some(current.run_id.clone());
        entry.task.metadata.insert(UAR_USAGE_METADATA.into(), usage.clone());
    }
    if current.contract.is_some()
        && (current.cancellation_requested || entry.task.status.state == TaskState::Canceled)
        && matches!(entry.task.status.state, TaskState::Completed | TaskState::Canceled | TaskState::Failed)
        && !entry.task.cleanup_unconfirmed()
        && entry.task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) != Some(&serde_json::Value::Bool(true)) {
        entry.held_close = Some(entry.task.status.clone());
        entry.task.metadata.insert("cleanup_unconfirmed".into(), serde_json::json!(true));
    }
    entry.durable = Some(current.clone());
    if entry.task.cleanup_unconfirmed() {
        entry.task.status.state = TaskState::Working;
    }
    if !current.cancellation_requested && persistence.supports_durable_client_tools()
        && let Some(batch) = persistence.load_client_tool_continuation_for_run(
            &current.owner_key, entry.tenant_id.as_deref(), &current.agent_id, &current.run_id,
        ).await.map_err(TaskError::Host)?
        && batch.state == crate::uar::persistence::client_tools::ClientToolContinuationState::Pending {
        if entry.turn.is_none() {
            project_settled_client_tools(&mut entry.task, manager, persistence, &current.run_id, &batch).await?;
        } else {
            // A pending durable batch proves the model yielded, not that the
            // actor mailbox has released this turn for another prompt.
            entry.task.status.state = TaskState::Working;
            entry.task.metadata.remove(super::client_tools::CLIENT_TOOLS_EXTENSION);
        }
    }
    let before = &current;
    let new_usage = entry.accounted_run_id.as_deref() == Some(before.run_id.as_str())
        && before.usage_run_id != entry.accounted_run_id;
    if !new_usage && serde_json::to_value(&before.task).map_err(|error| TaskError::Host(error.into()))?
        == serde_json::to_value(&entry.task).map_err(|error| TaskError::Host(error.into()))? {
        return Ok(());
    }
    let mut after = before.clone();
    after.revision = after.revision.checked_add(1).ok_or(TaskError::Conflict)?;
    after.task = entry.task.clone();
    if entry.accounted_run_id.as_deref() == Some(after.run_id.as_str()) {
        after.usage_run_id.clone_from(&entry.accounted_run_id);
    }
    if !persistence.compare_and_swap_a2a_binding(before, &after).await.map_err(TaskError::Host)? {
        return Err(TaskError::Conflict);
    }
    entry.durable = Some(after);
    Ok(())
}

impl A2AThreadService {
    async fn decide_durable(
        &self, owner: &ActorOwner, user: &crate::uar::security::claims::UserContext, agent: &str,
        binding: super::durable::A2aBinding, params: MessageSendParams, digest: String,
        capture: AuthenticatedCredentialCapture,
    ) -> Result<Task, TaskError> {
        if binding.cancellation_requested { return Err(TaskError::Conflict); }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Decision { id: String, approved: bool }
        let decision: Decision = serde_json::from_value(params.metadata.get("uar.approval").cloned()
            .ok_or(TaskError::Invalid("Approval decision is required"))?)
            .map_err(|_| TaskError::Invalid("Approval requires id and approved"))?;
        if params.task_id.as_deref() != Some(binding.task_id.as_str())
            || params.context_id.as_ref().is_some_and(|context| context != &binding.context_id) {
            return Err(TaskError::Invalid("Approval requires the exact task and context"));
        }
        let fresh = params.metadata.get(UAR_DELEGATION_CONTRACT_METADATA)
            .map(|value| serde_json::from_value::<UarDelegationContract>(value.clone()))
            .transpose().map_err(|_| TaskError::Invalid("UAR delegation contract is malformed"))?;
        if fresh != binding.contract { return Err(TaskError::Invalid("Approval requires its current peer delegation contract")); }
        if let Some(contract) = &fresh {
            contract.validate().map_err(|_| TaskError::Invalid("UAR delegation contract is invalid"))?;
            if contract.owner_id != owner.user_id() || contract.target_agent_id != agent
                || user.claims.uar_instance_id.as_deref() != Some(contract.source_instance_id.as_str())
                || self.instance_id.as_deref() != Some(contract.target_instance_id.as_str()) {
                return Err(TaskError::Invalid("Approval delegation does not match the authenticated peer"));
            }
        }
        let state = self.run_api.as_ref().ok_or_else(|| TaskError::Host(anyhow::anyhow!("Approval host unavailable")))?;
        let source_run = binding.task.metadata.get("uar.approval_sources")
            .and_then(|sources| sources.get(&decision.id)).and_then(serde_json::Value::as_str)
            .unwrap_or(&binding.run_id).to_owned();
        let (_, views) = state.manager.approval_records_for_context(user, &source_run, None).await.map_err(TaskError::Host)?;
        let view = views.into_iter().find(|view| view.record.challenge_id == decision.id).ok_or(TaskError::NotFound)?;
        if decision.approved && view.record.state == crate::uar::persistence::approval_decisions::ApprovalState::Pending
            && !view.resolvable {
            if source_run != binding.run_id {
                if binding.request_digest == digest { return self.get_durable(owner, agent, &binding.task_id).await; }
                return Err(TaskError::Conflict);
            }
            return self.resume_durable(owner, user, agent, binding, params, digest, capture, Some(view.record)).await;
        }
        crate::uar::api::routes::resolve_host_approval(Arc::clone(state), user.clone(), Some(capture),
            source_run, decision.id, decision.approved, view.record.workspace_id,
            crate::uar::api::routes::ResumeRequest::for_approval(), None, fresh).await
            .map_err(|_| TaskError::Conflict)?;
        if !decision.approved {
            let persistence = self.actors.persistence().map_err(TaskError::Host)?;
            let before = persistence.load_a2a_binding(&binding.owner_key, agent, &binding.task_id).await
                .map_err(TaskError::Host)?.ok_or(TaskError::NotFound)?;
            let mut after = before.clone();
            after.revision = after.revision.checked_add(1).ok_or(TaskError::Conflict)?;
            after.cancellation_requested = true;
            after.task.metadata.insert("uar_denied".into(), serde_json::json!(true));
            if !persistence.compare_and_swap_a2a_binding(&before, &after).await.map_err(TaskError::Host)? {
                return Err(TaskError::Conflict);
            }
        }
        self.get_durable(owner, agent, &binding.task_id).await
    }

    async fn resume_durable(
        &self, owner: &ActorOwner, user: &crate::uar::security::claims::UserContext, agent: &str,
        before: super::durable::A2aBinding, params: MessageSendParams, digest: String,
        capture: AuthenticatedCredentialCapture,
        approval: Option<crate::uar::persistence::approval_decisions::ApprovalRecord>,
    ) -> Result<Task, TaskError> {
        if before.cancellation_requested { return Err(TaskError::Conflict); }
        let state = self.run_api.as_ref().ok_or_else(|| TaskError::Host(anyhow::anyhow!("A2A host resume is unavailable")))?;
        let fresh_contract = params.metadata.get(UAR_DELEGATION_CONTRACT_METADATA)
            .map(|value| serde_json::from_value::<UarDelegationContract>(value.clone()))
            .transpose().map_err(|_| TaskError::Invalid("UAR delegation contract is malformed"))?;
        if fresh_contract != before.contract {
            return Err(TaskError::Invalid("Continuation requires its current peer delegation contract"));
        }
        if let Some(contract) = &fresh_contract {
            contract.validate().map_err(|_| TaskError::Invalid("UAR delegation contract is invalid"))?;
            if contract.owner_id != owner.user_id()
                || user.claims.uar_instance_id.as_deref() != Some(contract.source_instance_id.as_str())
                || self.instance_id.as_deref() != Some(contract.target_instance_id.as_str())
                || contract.target_agent_id != agent {
                return Err(TaskError::Invalid("Continuation delegation does not match the current authenticated peer"));
            }
        }
        if params.context_id.as_ref().is_some_and(|context| context != &before.context_id) {
            return Err(TaskError::Invalid("task and context do not match"));
        }
        let content = params.message.parts.iter().filter_map(|part| match part {
            Part::Text { text } => Some(text.as_str()), _ => None,
        }).collect::<Vec<_>>().join("\n");
        if approval.is_none() && content.trim().is_empty() { return Err(TaskError::Invalid("agent input must not be empty")); }
        if let Some(finding) = crate::uar::guardrails::screen_input(&content, &self.guardrails) {
            let blocked = match finding.category {
                crate::uar::guardrails::GuardrailCategory::Injection => self.guardrails.block_on_injection,
                crate::uar::guardrails::GuardrailCategory::Pii => self.guardrails.block_on_pii,
            };
            if blocked { return Err(TaskError::Invalid("Input rejected by guardrail policy")); }
        }
        let persistence = self.actors.persistence().map_err(TaskError::Host)?;
        let mut envelopes = persistence.list_checkpoint_resumes(&before.owner_key, &before.run_id)
            .await.map_err(TaskError::Host)?;
        let envelope = if let Some(record) = &approval {
            let checkpoint = &record.continuation.as_ref().ok_or(TaskError::Conflict)?.checkpoint_id;
            envelopes.into_iter().find(|envelope| &envelope.checkpoint_id == checkpoint).ok_or(TaskError::Conflict)?
        } else { envelopes.pop().ok_or(TaskError::Conflict)? };
        let source = envelope.source_run().map_err(TaskError::Host)?;
        if source.agent_id != agent { return Err(TaskError::NotFound); }
        self.authorize_task_output(user, agent, &before.task, &mut None).await?;
        let mut next = before.clone();
        next.prior_turns.push(before.native_turn().map_err(TaskError::Host)?);
        if next.initial_admission.is_none() { next.initial_admission = before.historical_initial(); }
        next.revision = next.revision.checked_add(1).ok_or(TaskError::Conflict)?;
        next.run_id = uuid::Uuid::new_v4().to_string();
        next.process_id = self.process_id.clone();
        next.runtime_epoch = Some(state.manager.runtime_epoch().to_owned());
        next.request_digest = digest;
        next.cancellation_requested = false;
        next.task.history.push(params.message);
        next.task.status.state = TaskState::Submitted;
        next.task.status.message = None;
        next.task.metadata.insert("run_id".into(), serde_json::json!(next.run_id));
        if let Some(record) = &approval {
            let sources = next.task.metadata.entry("uar.approval_sources".into()).or_insert_with(|| serde_json::json!({}));
            if let Some(sources) = sources.as_object_mut() {
                sources.insert(record.challenge_id.clone(), serde_json::json!(before.run_id));
            }
        }
        if !persistence.compare_and_swap_a2a_binding(&before, &next).await.map_err(TaskError::Host)? {
            return Err(TaskError::Conflict);
        }
        // Correlation is durable before execution. A canceled admission waiter
        // leaves an exact reserved identity, never a replayable task promise.
        let observed = next.clone();
        let observer_store = Arc::clone(&persistence);
        let observer_owner = owner.clone();
        let observer_manager = Arc::clone(&state.manager);
        let scope = observer_manager.lifecycle_scope();
        let events = observer_manager.subscribe(&observed.run_id).await;
        let observed_run_id = observed.run_id.clone();
        let cancellation = scope.cancellation_token();
        if events.is_none() {
            scope.record_unresolved_effect(format!("a2a-continuation-projection:{observed_run_id}"));
        } else if scope.spawn("a2a-continuation-projection", async move {
            let mut events = events.expect("checked above");
            let mut committed_work = observer_manager.subscribe_committed_work();
            let mut first_snapshot = true;
            loop {
                if !first_snapshot {
                    tokio::select! {
                        _ = cancellation.cancelled() => return Ok(()),
                        event = events.recv() => match event {
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                return Err(anyhow::anyhow!("A2A continuation lost its run event source"));
                            }
                        },
                        changed = committed_work.changed() => {
                            if changed.is_err() {
                                return Err(anyhow::anyhow!("A2A continuation lost its committed-work source"));
                            }
                        },
                    }
                }
                first_snapshot = false;
                let current = match observer_store.load_a2a_binding(&observed.owner_key, &observed.agent_id, &observed.task_id).await {
                    Ok(Some(current)) if current.run_id == observed.run_id => current,
                    _ => return Ok(()),
                };
                if current.cancellation_requested {
                    observer_manager.cancel_run_for_owner(&observer_owner, &current.run_id).await;
                }
                let task = match project_durable(observer_store.as_ref(), observer_manager.as_ref(), &observer_owner, &current.agent_id, current.clone()).await {
                    Ok(task) => task,
                    Err(error) => return Err(anyhow::anyhow!("A2A continuation projection failed: {error}")),
                };
                if matches!(task.status.state, TaskState::Completed | TaskState::Failed | TaskState::Canceled | TaskState::InputRequired) {
                    let mut updated = current.clone();
                    let Some(revision) = updated.revision.checked_add(1) else {
                        return Err(anyhow::anyhow!("A2A continuation revision overflow"));
                    };
                    updated.revision = revision;
                    updated.task = task;
                    match observer_store.compare_and_swap_a2a_binding(&current, &updated).await {
                        Ok(true) => return Ok(()),
                        Ok(false) => continue,
                        Err(error) => return Err(anyhow::anyhow!("A2A continuation projection failed: {error}")),
                    }
                }
            }
        }).is_err() {
            scope.record_unresolved_effect(format!("a2a-continuation-projection:{observed_run_id}"));
        }
        let resumed = if let Some(approval) = approval {
            crate::uar::api::routes::resolve_host_approval(Arc::clone(state), user.clone(), Some(capture),
                before.run_id, approval.challenge_id, true, approval.workspace_id,
                crate::uar::api::routes::ResumeRequest::for_approval(), Some(next.run_id.clone()), fresh_contract).await
                .map(|resolution| crate::uar::api::routes::CheckpointResumeReceipt { run_id: resolution.run_id, response: serde_json::json!({}) })
        } else {
            crate::uar::api::routes::resume_checkpoint_admitted(
                Arc::clone(state), user.clone(), Some(axum::Extension(capture)), before.run_id,
                envelope.checkpoint_id, crate::uar::api::routes::ResumeRequest::for_input(content),
                None, Some(next.run_id.clone()), fresh_contract,
            ).await
        };
        match resumed {
            Ok(receipt) if receipt.run_id == next.run_id => self.get_durable(owner, agent, &next.task_id).await,
            Ok(_) => Err(TaskError::Host(anyhow::anyhow!("A2A continuation correlation mismatch"))),
            Err(response) => {
                tracing::warn!(status = %response.status(), "A2A protected continuation was not confirmed");
                Err(TaskError::Conflict)
            }
        }
    }
}

async fn project_durable(
    persistence: &dyn crate::uar::persistence::PersistenceLayer,
    manager: &crate::uar::runtime::manager::RunManager, owner: &ActorOwner, agent: &str,
    record: super::durable::A2aBinding,
) -> Result<Task, TaskError> {
        if record.settled_projection() {
            let mut task = record.task;
            task.metadata.insert("run_id".into(), serde_json::json!(record.run_id));
            return Ok(task);
        }
        // Earlier v1 rows could commit the usage with a settled task and
        // exact native run before the explicit per-turn tag existed.
        let committed_historical_usage = !record.legacy && record.initial_admission.is_none()
            && record.usage_run_id.is_none()
            && record.context_closed()
            && record.task.metadata.get("run_id").and_then(serde_json::Value::as_str)
                == Some(record.run_id.as_str())
            && record.task.metadata.get(UAR_USAGE_METADATA).cloned()
                .and_then(|usage| serde_json::from_value::<UarUsageReceipt>(usage).ok())
                .is_some_and(|usage| usage.validate().is_ok());
        let mut task = record.task;
        task.metadata.insert("run_id".into(), serde_json::json!(record.run_id));
        if task.status.state == TaskState::Canceled
            && task.metadata.get("uar.cancellation_excluded_epoch").is_some() { return Ok(task); }
        let roots = persistence.list_agent_threads(owner.user_id(), &record.run_id)
            .await.map_err(TaskError::Host)?;
        let children_settled = roots.iter().filter(|record| record.thread.parent_thread_id.is_some()).all(|record| {
            let child = &record.thread;
            child.status.is_terminal() && !matches!(&child.result,
                Some(AgentThreadResult::Failed { code, .. }) if code.contains("unconfirmed") || code.contains("unknown"))
                && (child.remote.is_none() || matches!(&child.result,
                    Some(AgentThreadResult::Completed { .. } | AgentThreadResult::Cancelled)))
        });
        if let Some(root) = roots.into_iter().find(|root| root.thread.parent_thread_id.is_none()
            && root.thread.root_run_id == record.run_id && root.thread.thread_id == root.thread.root_thread_id
            && root.thread.owner_id == owner.user_id() && root.thread.artifact_id == agent
            && root.thread.run_id.as_deref() == Some(record.run_id.as_str())) {
            task.metadata.remove("execution_unconfirmed");
            task.metadata.insert("thread_id".into(), serde_json::json!(root.thread.thread_id));
            task.status.timestamp = Some(root.thread.updated_at.to_rfc3339());
            task.metadata.insert("root_run_id".into(), serde_json::json!(root.thread.root_run_id));
            task.metadata.insert("canonical_path".into(), serde_json::json!(root.thread.canonical_path));
            // A local cancellation signal precedes the producer join. After a
            // restart, only the committed root and settled children prove closure.
            if (record.cancellation_requested || matches!(&root.thread.result, Some(AgentThreadResult::Cancelled)))
                && (!children_settled || (manager.get_run_for_owner(owner, &record.run_id).await.is_some()
                    && manager.settled_run_status(&record.run_id).await.is_none())) {
                task.status.state = TaskState::Working;
                task.status.message = None;
                task.metadata.insert("cleanup_unconfirmed".into(), serde_json::json!(true));
                return Ok(task);
            }
            match root.thread.result {
                Some(AgentThreadResult::Completed { output }) => {
                    if record.cancellation_requested && children_settled { task.metadata.remove("cleanup_unconfirmed"); }
                    task.status.state = TaskState::Completed;
                    task.status.message = Some(Message::agent_text(output.clone()));
                    if !task.history.last().is_some_and(|message| message.role == Role::Agent) {
                        task.history.push(Message::agent_text(output));
                    }
                }
                Some(AgentThreadResult::Yielded { .. }) => task.status.state = TaskState::InputRequired,
                Some(AgentThreadResult::Cancelled) => {
                    task.status.state = TaskState::Canceled;
                    task.status.message = None;
                    task.metadata.remove("cleanup_unconfirmed");
                }
                Some(AgentThreadResult::Failed { code, .. }) => {
                    if code.ends_with("persistence_unconfirmed") {
                        task.metadata.insert("context_unconfirmed".into(), serde_json::json!(true));
                    }
                    task.status.state = TaskState::Failed;
                    if code.contains("cleanup_unconfirmed") {
                        task.metadata.insert("cleanup_unconfirmed".into(), serde_json::json!(true));
                    }
                }
                None => {
                    task.status.state = if root.thread.status == crate::uar::runtime::thread::AgentThreadStatus::Waiting {
                        TaskState::InputRequired
                    } else {
                        // A stored running row outlives its producing process.
                        // Only the host registry can still observe a live run.
                        if manager.get_run_for_owner(owner, &record.run_id).await.is_none() {
                            task.metadata.insert("execution_unconfirmed".into(), serde_json::json!(true));
                        }
                        TaskState::Working
                    };
                }
            }
        } else {
            task.metadata.insert("execution_unconfirmed".into(), serde_json::json!(true));
        }
        if record.contract.is_some() && matches!(task.status.state, TaskState::Completed | TaskState::Canceled | TaskState::Failed) {
            if record.usage_run_id.as_deref() != Some(record.run_id.as_str()) && !committed_historical_usage {
                task.status.state = TaskState::Working;
                task.metadata.remove(UAR_USAGE_METADATA);
                task.metadata.insert("execution_unconfirmed".into(), serde_json::json!(true));
            } else if (record.cancellation_requested || task.status.state == TaskState::Canceled)
                && task.metadata.get(UAR_CLEANUP_CLOSED_METADATA) != Some(&serde_json::Value::Bool(true)) {
                task.metadata.insert("cleanup_unconfirmed".into(), serde_json::json!(true));
            }
        }
        if task.cleanup_unconfirmed() || task.metadata.get("context_unconfirmed") == Some(&serde_json::Value::Bool(true)) {
            task.status.state = TaskState::Working;
            if manager.get_run_for_owner(owner, &record.run_id).await.is_none() {
                task.metadata.insert("execution_unconfirmed".into(), serde_json::json!(true));
            }
        }
        Ok(task)
}
