//! Trusted-host adapter for a user-addressed actor session. Root records are
//! committed before kernel entry; terminal records before mailbox replies.

use crate::uar::security::credential_capture::AuthenticatedCredentialCapture;
use std::sync::Arc;

use anyhow::Context;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::uar::domain::artifact::AgentArtifact;
use crate::uar::persistence::{
    PersistenceLayer,
    agent_threads::{self, PersistedAgentThread},
};
use crate::uar::runtime::{manager::RunManager, turn::RunExecutionRequest};

use super::{AgentThread, AgentThreadResult};

/// Host-owned root handoff. The actor retains this through producer completion
/// so even an assembly failure leaves an attached tree available for cleanup.
#[derive(Clone)]
pub(crate) struct ActorRootBinding {
    pub(crate) record: PersistedAgentThread,
    /// Exact persisted conversation captured by the owner-qualified A2A admission.
    pub(crate) a2a_session: Option<crate::session::Session>,
    pub(crate) artifacts: Option<super::artifacts::RunArtifactCollector>,
    pub(crate) graph_terminal: Arc<std::sync::OnceLock<Arc<super::super::manager::GraphTerminal>>>,
    pub(crate) graph_tools:
        Arc<std::sync::OnceLock<Arc<crate::uar::runtime::graph::tools::GraphToolHost>>>,
    pub(crate) sandbox: Arc<
        std::sync::OnceLock<(
            Arc<crate::sandbox::execution::SandboxSupervisor>,
            crate::sandbox::execution::SandboxRun,
        )>,
    >,
    pub(crate) terminal: Arc<
        std::sync::OnceLock<(
            Arc<crate::uar::tools::terminal_process::TerminalSupervisor>,
            crate::uar::tools::terminal_process::TerminalRun,
        )>,
    >,
    pub(crate) persistence: Arc<dyn PersistenceLayer>,
    pub(crate) service: Arc<std::sync::OnceLock<Arc<super::service::ThreadService>>>,
    pub(crate) ready: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) producer: Arc<tokio::sync::Mutex<ActorProducer>>,
}

#[derive(Default)]
pub(crate) struct ActorProducer {
    pub(crate) handle: Option<tokio::task::JoinHandle<()>>,
    failure: Option<String>,
}

impl ActorRootBinding {
    pub(crate) async fn shutdown(&self) -> anyhow::Result<()> {
        self.ready
            .store(false, std::sync::atomic::Ordering::Release);
        // Retain every exact scope after a failed cleanup. A terminal producer
        // receipt alone cannot prove its sandbox/process resources were reaped.
        // Attempt every family even if an earlier one remains unresolved.
        let mut failure = None;
        if let Some(host) = self.graph_tools.get() {
            if let Err(error) = host.shutdown().await {
                failure.get_or_insert(error);
            }
        }
        if let Some((host, scope)) = self.terminal.get() {
            if let Err(error) = host.finish_run(scope).await {
                failure.get_or_insert(anyhow::Error::from(error));
            }
        }
        if let Some(service) = self.service.get() {
            if let Err(error) = service.shutdown().await {
                failure.get_or_insert(error);
            }
        }
        if let Some((host, scope)) = self.sandbox.get() {
            if let Err(error) = host.finish_run(scope).await {
                failure.get_or_insert(anyhow::Error::from(error));
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Called by the actor/registry, never by its own executing producer. Keep
    /// the handle in its slot across await so an abandoned stop is resumable.
    pub(crate) async fn finish(&self) -> anyhow::Result<()> {
        let joined = {
            let mut producer = self.producer.lock().await;
            if let Some(handle) = producer.handle.as_mut() {
                let outcome = handle.await;
                producer.handle = None;
                producer.failure = outcome.err().map(|error| error.to_string());
            }
            match &producer.failure {
                Some(error) => Err(anyhow::anyhow!("Actor root producer failed: {error}")),
                None => Ok(()),
            }
        };
        let cleaned = self.shutdown().await;
        joined.and(cleaned)
    }
}

/// Serialized by the actor mailbox. Conversation history is owned by the run
/// kernel's session, not a second vector in the actor.
pub(crate) struct ActorThreadSession {
    owner: crate::uar::runtime::actor::messages::ActorOwner,
    artifact: AgentArtifact,
    session_id: String,
    manager: Arc<RunManager>,
    persistence: Arc<dyn PersistenceLayer>,
    cancellation: CancellationToken,
    current: Option<PersistedAgentThread>,
    /// An uncertain write cannot authorize another turn or a blind retry.
    uncertain: Option<PersistedAgentThread>,
    state: watch::Sender<Option<PersistedAgentThread>>,
    owned_root: Arc<tokio::sync::Mutex<Option<ActorRootBinding>>>,
    remote_constraints: Option<RemoteRootConstraints>,
    instance: Option<InstanceRootConstraints>,
    /// Outer option distinguishes a fresh A2A context from other actor roots.
    a2a_context: Option<Option<crate::session::Session>>,
    #[cfg(test)]
    lose_next_persist_ack: bool,
}

/// A verified activation's immutable catalog, epoch, and cold-start history.
#[derive(Clone)]
pub(crate) struct InstanceRootConstraints {
    pub(crate) bound: crate::uar::compiler::collaboration::BoundAgentRun,
    pub(crate) owner_key: String,
    pub(crate) workspace_id: String,
    pub(crate) catalog: Arc<crate::uar::compiler::collaboration::CollaborationCatalogService>,
    pub(crate) epoch: crate::uar::runtime::instance::InstanceEpochBinding,
    pub(crate) restored_history: Vec<crate::llm::Message>,
}

#[derive(Clone)]
pub(crate) struct RemoteRootConstraints {
    pub(crate) a2a_delegation: Option<crate::uar::api::a2a::contract::UarDelegationContract>,
    pub(crate) presentation_negotiation:
        Option<crate::uar::a2ui::presentation_selection::PresentationNegotiation>,
    pub(crate) policy: crate::uar::domain::policy::EffectiveRunPolicy,
    pub(crate) budgets: super::policy_intersection::ThreadBudgets,
    pub(crate) usage_grant: crate::uar::runtime::cost_budget::RemoteUsageGrantBinding,
    pub(crate) sandbox: super::policy_intersection::SandboxPermissions,
}

impl ActorThreadSession {
    pub(crate) fn new(
        owner: crate::uar::runtime::actor::messages::ActorOwner,
        artifact: AgentArtifact,
        session_id: String,
        manager: Arc<RunManager>,
        persistence: Arc<dyn PersistenceLayer>,
        cancellation: CancellationToken,
        state: watch::Sender<Option<PersistedAgentThread>>,
        owned_root: Arc<tokio::sync::Mutex<Option<ActorRootBinding>>>,
    ) -> Self {
        Self::new_with_constraints(
            owner,
            artifact,
            session_id,
            manager,
            persistence,
            cancellation,
            state,
            owned_root,
            None,
            None,
        )
    }

    pub(crate) fn new_with_constraints(
        owner: crate::uar::runtime::actor::messages::ActorOwner,
        artifact: AgentArtifact,
        session_id: String,
        manager: Arc<RunManager>,
        persistence: Arc<dyn PersistenceLayer>,
        cancellation: CancellationToken,
        state: watch::Sender<Option<PersistedAgentThread>>,
        owned_root: Arc<tokio::sync::Mutex<Option<ActorRootBinding>>>,
        remote_constraints: Option<RemoteRootConstraints>,
        instance: Option<InstanceRootConstraints>,
    ) -> Self {
        Self {
            owner,
            artifact,
            session_id,
            manager,
            persistence,
            cancellation,
            current: None,
            uncertain: None,
            state,
            owned_root,
            remote_constraints,
            instance,
            a2a_context: None,
            #[cfg(test)]
            lose_next_persist_ack: false,
        }
    }

    pub(crate) fn with_a2a_context(mut self, history: Option<Option<crate::session::Session>>) -> Self {
        self.a2a_context = history;
        self
    }

    #[cfg(all(test, feature = "surreal-backend"))]
    fn inject_lost_persist_ack(&mut self) {
        self.lose_next_persist_ack = true;
    }

    /// Execute one direct user turn through RunManager with an exact artifact.
    /// This entry is not a model-controlled child spawn or authorization grant.
    pub(crate) async fn execute(
        &mut self,
        content: String,
    ) -> anyhow::Result<PersistedAgentThread> {
        self.execute_named(content, uuid::Uuid::new_v4().to_string(), None)
            .await
    }

    pub(crate) async fn execute_named(
        &mut self,
        content: String,
        run_id: String,
        artifacts: Option<super::artifacts::RunArtifactCollector>,
    ) -> anyhow::Result<PersistedAgentThread> {
        self.execute_named_with_capture(
            content,
            run_id,
            artifacts,
            AuthenticatedCredentialCapture::default(),
        )
        .await
    }

    /// Renew credential roles only for the same captured principal/namespace.
    pub(crate) fn refresh_owner(
        &mut self,
        owner: crate::uar::runtime::actor::messages::ActorOwner,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.owner == owner,
            "Actor authority belongs to another owner"
        );
        self.owner = owner;
        Ok(())
    }

    pub(crate) async fn execute_named_with_capture(
        &mut self,
        content: String,
        run_id: String,
        artifacts: Option<super::artifacts::RunArtifactCollector>,
        credential_capture: AuthenticatedCredentialCapture,
    ) -> anyhow::Result<PersistedAgentThread> {
        self.execute_named_with_client_tools(content, run_id, artifacts, credential_capture, None, None)
            .await
    }

    pub(crate) async fn execute_named_with_client_tools(
        &mut self,
        content: String,
        run_id: String,
        artifacts: Option<super::artifacts::RunArtifactCollector>,
        credential_capture: AuthenticatedCredentialCapture,
        client_tools: Option<crate::uar::runtime::turn::client_tools::ClientToolInput>,
        dispatch: Option<crate::uar::api::a2a::durable::A2aDispatchAttempt>,
    ) -> anyhow::Result<PersistedAgentThread> {
        if let Some(attempt) = dispatch { self.claim_a2a_dispatch(&run_id, attempt).await?; }
        if client_tools.is_some() && self.instance.is_none() {
            // A caller handoff releases the previous root. A warm mailbox must
            // not turn its old artifact into authority for the next root.
            self.artifact = self
                .manager
                .resolve_registered_agent(&self.artifact.id)
                .await
                .context("caller_tool_current_agent_unavailable")?;
        }
        let mut request = match &self.instance {
            Some(instance) => {
                let mut request = RunExecutionRequest::from_bound_agent(
                    instance.bound.clone(),
                    content,
                    instance.owner_key.clone(),
                    instance.workspace_id.clone(),
                    Arc::clone(&instance.catalog),
                );
                request.instance_binding = Some(instance.epoch.for_run(&run_id));
                let represented = !instance.epoch.representation_grants.is_empty();
                if represented {
                    if let Some(binding) = &mut request.collaboration_binding {
                        binding.instance_authority = request.instance_binding.clone();
                    }
                }
                // Fresh represented roots admit no imported history. Real
                // history remains supplied and is rejected by that contract.
                request.host_history = if represented && instance.restored_history.is_empty() {
                    None
                } else {
                    Some(instance.restored_history.clone())
                };
                request.with_verified_owner(self.owner.clone())
            }
            None => RunExecutionRequest::new(self.artifact.clone(), content)
                .with_verified_owner(self.owner.clone()),
        };
        if let Some(saved) = &self.a2a_context {
            request.host_history = Some(saved.as_ref().map(crate::session::Session::messages).unwrap_or_default());
        }
        request = request.with_credential_capture(Some(credential_capture));
        request.client_tools = client_tools;
        if let Some(constraints) = &self.remote_constraints {
            request.a2a_delegation = constraints.a2a_delegation.clone();
            request.presentation_negotiation = constraints
                .presentation_negotiation
                .clone()
                .unwrap_or_default();
            if request.client_tools.is_some() && self.instance.is_none() {
                // Resolve current agent/global policy again. Delegated policy
                // remains a ceiling rather than replacing that fresh policy.
                request.host_policy_constraint = Some(match &constraints.a2a_delegation {
                    Some(contract) => contract.execution_policy(),
                    None => {
                        use crate::uar::domain::policy::{ResourceSelection, RunPolicy};
                        RunPolicy {
                            version: constraints.policy.version,
                            chat_mode: Some(constraints.policy.chat_mode),
                            agent_id: constraints.policy.agent_id.clone(),
                            model: constraints.policy.model.clone(),
                            skills: ResourceSelection::selected(
                                constraints.policy.skills.ids.clone(),
                            ),
                            tools: ResourceSelection::selected(
                                constraints.policy.tools.ids.clone(),
                            ),
                            mcp_servers: ResourceSelection::selected(
                                constraints.policy.mcp_servers.ids.clone(),
                            ),
                            knowledge_bases: ResourceSelection::selected(
                                constraints.policy.knowledge_bases.ids.clone(),
                            ),
                            presentations: ResourceSelection::selected(
                                constraints.policy.presentations.ids.clone(),
                            ),
                            memory_enabled: Some(constraints.policy.memory_enabled),
                            prompt_caching_enabled: Some(constraints.policy.prompt_caching_enabled),
                            context_strategy: Some(constraints.policy.context_strategy.clone()),
                            tool_approval: constraints.policy.tool_approval,
                        }
                    }
                });
            } else {
                request.resolved_policy = Some(constraints.policy.clone());
            }
            request.host_budget_constraint = Some(constraints.budgets.clone());
            request.host_usage_grant = Some(constraints.usage_grant.clone());
            request.host_sandbox_constraint = Some(constraints.sandbox.clone());
        }
        request.session_id = Some(self.session_id.clone());
        self.execute_request(request, run_id, None, artifacts).await
    }

    /// No root, model, tool or child can start for this envelope without the
    /// exact admission transition. A previous claim cannot be replayed.
    async fn claim_a2a_dispatch(
        &self, run_id: &str, attempt: crate::uar::api::a2a::durable::A2aDispatchAttempt,
    ) -> anyhow::Result<()> {
        use crate::uar::api::a2a::durable::{A2aBinding, A2aDispatch};
        let owner = self.owner.session_owner_key()?;
        let before = self.persistence.load_a2a_binding(&owner, &self.artifact.id, &attempt.task_id)
            .await?.ok_or_else(|| anyhow::anyhow!("a2a_dispatch_missing"))?;
        let context = A2aBinding::storage_key_for(&owner, &self.artifact.id, &before.context_id);
        anyhow::ensure!(!before.legacy && !before.cancellation_requested && before.run_id == run_id
            && before.request_digest == attempt.digest && before.unclaimed()
            && self.session_id == format!("a2a-context-{context}"), "a2a_dispatch_unavailable");
        let mut after = before.clone();
        after.revision = before.revision.checked_add(1).ok_or_else(|| anyhow::anyhow!("A2A revision exhausted"))?;
        let initial = after.initial_admission.as_mut().ok_or_else(|| anyhow::anyhow!("a2a_dispatch_missing"))?;
        initial.dispatch = A2aDispatch::Claimed { attempt_id: attempt.attempt_id };
        after.process_id = attempt.process_id;
        after.runtime_epoch = Some(self.manager.runtime_epoch().to_owned());
        anyhow::ensure!(self.persistence.compare_and_swap_a2a_binding(&before, &after).await?, "a2a_dispatch_lost");
        self.manager.notify_committed_work();
        Ok(())
    }

    /// Reuse the owned root lifecycle for a graph request without discarding
    /// checkpoint history, resolved policy, attachments or captured resources.
    /// A preparation observer does not keep an otherwise abandoned graph alive.
    pub(crate) async fn execute_request(
        &mut self,
        request: RunExecutionRequest,
        run_id: String,
        prepared: Option<tokio::sync::oneshot::Sender<()>>,
        artifacts: Option<super::artifacts::RunArtifactCollector>,
    ) -> anyhow::Result<PersistedAgentThread> {
        anyhow::ensure!(
            request.verified_owner.as_ref() == Some(&self.owner)
                && request.user_id.as_deref() == Some(self.owner.user_id())
                && request.artifact.id == self.artifact.id
                && request.session_id.as_deref() == Some(self.session_id.as_str()),
            "actor_root_request_scope_mismatch"
        );
        if let Some(artifacts) = &artifacts {
            artifacts
                .check_binding(&self.owner, &run_id)
                .context("actor_root_artifact_scope_failed")?;
        }
        if let Some(binding) = &request.collaboration_binding {
            binding
                .revalidate(&request.artifact)
                .await
                .context("actor_root_catalog_binding_failed")?;
        }
        if let Some(binding) = &request.instance_binding {
            binding
                .revalidate()
                .await
                .context("actor_root_instance_epoch_failed")?;
        }
        let instance_binding = request.instance_binding.clone();
        let team_binding = request.collaboration_binding.clone();
        self.settle_uncertain()
            .await
            .context("actor_root_previous_recovery_failed")?;
        if self.cancellation.is_cancelled() {
            anyhow::bail!("Actor has been stopped");
        }
        if self
            .current
            .as_ref()
            .is_some_and(|current| !current.thread.status.is_terminal())
        {
            anyhow::bail!("The preceding actor root has not reached a terminal state");
        }
        // A conversation may span many root runs. Reusing a root thread while
        // changing only run_id would retain the previous run's tree identity,
        // approval root and admission counters. History remains in session_id;
        // the durable roots remain separate and are never overwritten.
        let mut next = AgentThread::root(
            self.owner.user_id().to_owned(),
            self.artifact.id.clone(),
            run_id.clone(),
        )
        .context("actor_root_identity_failed")?;
        if let Some(attempt) = team_binding.as_ref().and_then(|b| b.team_attempt.as_ref()) {
            anyhow::ensure!(
                !attempt.root_id.is_empty() && attempt.approval_scope_id == attempt.root_id,
                "TEAM_SCOPE_DENIED"
            );
            next.thread_id = attempt.root_id.clone();
            next.root_thread_id = attempt.root_id.clone();
        }
        let record = self
            .persist(next)
            .await
            .context("actor_root_registration_failed")?;
        let root = ActorRootBinding {
            record,
            a2a_session: self.a2a_context.take().flatten(),
            artifacts,
            persistence: Arc::clone(&self.persistence),
            graph_terminal: Arc::new(std::sync::OnceLock::new()),
            graph_tools: Arc::new(std::sync::OnceLock::new()),
            sandbox: Arc::new(std::sync::OnceLock::new()),
            terminal: Arc::new(std::sync::OnceLock::new()),
            service: Arc::new(std::sync::OnceLock::new()),
            ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            producer: Arc::new(tokio::sync::Mutex::new(ActorProducer::default())),
        };
        *self.owned_root.lock().await = Some(root.clone());

        let completion = self
            .manager
            .start_hosted_root_turn(
                request,
                root.clone(),
                self.cancellation.child_token(),
                prepared.is_none(),
            )
            .await;
        if let Some(prepared) = prepared {
            let _ = prepared.send(());
        }
        let result = completion
            .await
            .unwrap_or_else(|_| AgentThreadResult::Failed {
                code: "kernel_completion_closed".into(),
                message: "Run ended without a terminal completion record".into(),
            });
        let outcome = self.finish_root_turn(&root, result, instance_binding.as_ref(), team_binding.as_ref()).await;
        if let Some(terminal) = root.graph_terminal.get() {
            self.manager.release_graph_terminal(
                &run_id, terminal,
                outcome.as_ref().ok().and_then(|stored| stored.thread.result.as_ref()),
                outcome.is_err(),
            ).await;
        }
        outcome
    }

    async fn finish_root_turn(
        &mut self,
        root: &ActorRootBinding,
        mut result: AgentThreadResult,
        instance_binding: Option<&crate::uar::runtime::instance::InstanceEpochBinding>,
        team_binding: Option<&crate::uar::runtime::turn::CollaborationRunBinding>,
    ) -> anyhow::Result<PersistedAgentThread> {
        if let Err(error) = root.finish().await {
            tracing::error!(%error, "Actor root retains unresolved child cleanup");
            result = AgentThreadResult::Failed {
                code: "thread_cleanup_unconfirmed".into(),
                message: "Child thread cleanup remains unconfirmed".into(),
            };
        } else {
            self.owned_root.lock().await.take();
        }
        if let Err(error) = self.persist_a2a_outputs(root).await {
            tracing::error!(%error, "A2A output persistence is unconfirmed");
            if !matches!(&result, AgentThreadResult::Failed { code, .. } if code == "thread_cleanup_unconfirmed")
            {
                result = AgentThreadResult::Failed {
                    code: "a2a_persistence_unconfirmed".into(),
                    message: "A2A conversation or artifact persistence could not be confirmed"
                        .into(),
                };
            }
        }
        if self.instance.is_some()
            && let Err(error) = self
                .manager
                .persist_instance_session(&self.owner, &self.session_id)
                .await
        {
            tracing::error!(%error, "Logical instance conversation persistence is unconfirmed");
            if !matches!(&result, AgentThreadResult::Failed { code, .. } if code == "thread_cleanup_unconfirmed") {
                result = AgentThreadResult::Failed {
                    code: "session_persistence_unconfirmed".into(),
                    message: "Conversation history could not be confirmed in storage".into(),
                };
            }
        }
        if matches!(result, AgentThreadResult::Completed { .. }) {
            if let Some(binding) = team_binding {
                if let Some(control) = binding
                    .team_yield
                    .lock()
                    .map_err(|_| anyhow::anyhow!("TEAM_EFFECTS_UNCERTAIN"))?
                    .clone()
                {
                    result = AgentThreadResult::Yielded { control };
                }
            }
        }
        let mut next = self
            .current
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Actor thread registration is missing"))?
            .thread
            .clone();
        next.finish_turn(result)?;
        if let Some(binding) = instance_binding {
            binding
                .revalidate()
                .await
                .context("actor_root_terminal_epoch_failed")?;
        }
        self.persist(next)
            .await
            .context("actor_root_terminal_persistence_failed")
    }

    /// Commit transport-owned artifacts and host conversation before a durable
    /// terminal thread can release its context. The binding is correlation only.
    async fn persist_a2a_outputs(&self, root: &ActorRootBinding) -> anyhow::Result<()> {
        if !self.persistence.supports_durable_a2a_bindings() {
            return Ok(());
        }
        let Some(principal) = self.owner.credential_principal() else {
            return Ok(());
        };
        let owner_key = principal.storage_key();
        let records = self
            .persistence
            .list_a2a_bindings(&owner_key, &self.artifact.id)
            .await?;
        let Some(mut before) = records
            .into_iter()
            .find(|record| record.run_id == root.record.thread.root_run_id)
        else {
            return Ok(());
        };
        let expected_session = format!(
            "a2a-context-{}",
            crate::uar::api::a2a::durable::A2aBinding::storage_key_for(
                &owner_key,
                &self.artifact.id,
                &before.context_id
            )
        );
        anyhow::ensure!(
            self.session_id == expected_session,
            "A2A host context identity mismatch"
        );
        self.manager
            .persist_instance_session(&self.owner, &self.session_id)
            .await?;
        let artifacts = if let Some(collector) = &root.artifacts {
            collector.check_binding(&self.owner, &before.run_id)?;
            collector.close()?;
            collector.snapshot()?
        } else {
            Vec::new()
        };
        if artifacts.is_empty() && before.contract.is_none() { return Ok(()); }
        loop {
            let mut after = before.clone();
            after.retain_governed_usage(&self.manager)?;
            after.revision = after
                .revision
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("A2A revision exhausted"))?;
            for artifact in &artifacts {
                if !after
                    .task
                    .artifacts
                    .iter()
                    .any(|existing| existing.artifact_id == artifact.artifact_id)
                {
                    after
                        .task
                        .artifacts
                        .push(crate::uar::api::a2a::types::Artifact {
                            artifact_id: artifact.artifact_id.clone(),
                            name: Some(artifact.name.clone()),
                            description: Some(artifact.description.clone()),
                            parts: vec![crate::uar::api::a2a::types::Part::Data {
                                data: artifact.data.clone(),
                            }],
                            metadata: std::collections::HashMap::new(),
                        });
                }
            }
            if self
                .persistence
                .compare_and_swap_a2a_binding(&before, &after)
                .await?
            {
                return Ok(());
            }
            // Cancellation intent and projection can race this final receipt.
            // Reload the same run; never move receipts to a successor run.
            let current = self
                .persistence
                .load_a2a_binding(&owner_key, &self.artifact.id, &before.task_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("A2A binding disappeared"))?;
            anyhow::ensure!(current.run_id == before.run_id, "A2A output run changed");
            before = current;
        }
    }

    /// After the owning worker has ended, settle its exact receipts and close
    /// any root whose execution was interrupted before a terminal write.
    pub(crate) async fn finish_abandoned(&mut self) -> anyhow::Result<()> {
        self.settle_uncertain().await?;
        if let Some(current) = &self.current
            && !current.thread.status.is_terminal()
        {
            if let Some(instance) = &self.instance {
                instance
                    .epoch
                    .for_run(&current.thread.root_run_id)
                    .revalidate()
                    .await?;
            }
            let mut next = current.thread.clone();
            next.finish_turn(if self.cancellation.is_cancelled() {
                AgentThreadResult::Cancelled
            } else {
                AgentThreadResult::Failed {
                    code: "root_worker_interrupted".into(),
                    message: "Root worker ended before its terminal record".into(),
                }
            })?;
            self.persist(next).await?;
        }
        Ok(())
    }

    /// Reconcile a previous mailbox operation before accepting another one.
    /// A recovered start belongs to the failed request: never substitute the
    /// new prompt or replay a model call whose caller already received failure.
    pub(crate) async fn settle_uncertain(&mut self) -> anyhow::Result<()> {
        {
            let mut owned_root = self.owned_root.lock().await;
            if let Some(root) = owned_root.as_ref() {
                root.finish().await?;
            }
            owned_root.take();
        }
        if self.uncertain.is_none() {
            return Ok(());
        }
        let recovered = self.reconcile_exact().await?;
        if !recovered.thread.status.is_terminal() {
            // A start write is awaited before kernel entry. If it remained
            // uncertain when execute returned, no model/tool work was started.
            let mut next = recovered.thread;
            next.finish_turn(if self.cancellation.is_cancelled() {
                AgentThreadResult::Cancelled
            } else {
                AgentThreadResult::Failed {
                    code: "kernel_not_started".into(),
                    message: "Turn could not start while its registration was unconfirmed".into(),
                }
            })?;
            self.persist(next).await?;
        }
        Ok(())
    }

    /// Only an exact owner-qualified snapshot proves this write committed.
    /// Absence, an older revision, or a failed read does not prove rollback and
    /// must not authorize a replacement ID, a repeated write, or another turn.
    async fn reconcile_exact(&mut self) -> anyhow::Result<PersistedAgentThread> {
        let expected = self
            .uncertain
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Actor has no uncertain transition"))?
            .clone();
        let stored = self
            .persistence
            .load_agent_thread(self.owner.user_id(), &expected.thread.thread_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Actor transition is not yet confirmed in storage"))?;
        stored.validate(self.owner.user_id())?;
        if stored != expected {
            anyhow::bail!("Stored actor transition does not match the pending write");
        }
        self.publish_committed(stored.clone());
        Ok(stored)
    }

    async fn persist(&mut self, next: AgentThread) -> anyhow::Result<PersistedAgentThread> {
        if self.uncertain.is_some() {
            anyhow::bail!("Actor has an unresolved persistence write; refusing another write");
        }
        let previous = self
            .current
            .as_ref()
            .filter(|current| current.thread.thread_id == next.thread_id);
        if previous.is_none()
            && self
                .current
                .as_ref()
                .is_some_and(|current| !current.thread.status.is_terminal())
        {
            anyhow::bail!("Cannot replace a live actor root");
        }
        let expected = match previous {
            Some(current) => {
                agent_threads::next_record(self.owner.user_id(), current, current.revision, &next)?
            }
            None => agent_threads::new_root(self.owner.user_id(), &next)?,
        };
        self.uncertain = Some(expected.clone());
        let write = match previous {
            Some(current) => {
                self.persistence
                    .update_agent_thread(self.owner.user_id(), current.revision, &next)
                    .await
            }
            None => {
                self.persistence
                    .create_agent_root(self.owner.user_id(), &next)
                    .await
            }
        };
        // #421 fixture seam: the actual store committed successfully, but its
        // caller loses that one acknowledgement. Production readback below is
        // unchanged; no public fault API or alternate persistence path exists.
        #[cfg(test)]
        let write = if write.is_ok() && std::mem::take(&mut self.lose_next_persist_ack) {
            Err(anyhow::anyhow!(
                "fixture lost the committed actor acknowledgement"
            ))
        } else {
            write
        };
        let stored = match write {
            Ok(stored) => stored,
            Err(write_error) => {
                // An acknowledged read may recover a lost commit response in
                // this same request. This never retries the mutation itself.
                return self.reconcile_exact().await.map_err(|read_error| {
                    write_error.context(format!("Actor write remains unresolved: {read_error}"))
                });
            }
        };
        stored.validate(self.owner.user_id())?;
        if stored != expected {
            anyhow::bail!("Thread store returned a different actor transition");
        }
        self.publish_committed(stored.clone());
        Ok(stored)
    }

    fn publish_committed(&mut self, stored: PersistedAgentThread) {
        self.current = Some(stored.clone());
        self.uncertain = None;
        // The actor registry retains the receiver; an absent observer does not
        // undo the confirmed database write or turn it into a failed operation.
        let _ = self.state.send(Some(stored));
    }
}

#[cfg(all(test, feature = "surreal-backend"))]
mod persistence_ack_tests {
    use super::*;
    use crate::config::LlmConfig;
    use crate::uar::persistence::providers::surreal::{HostSurrealBackend, SurrealDbProvider};
    use crate::uar::runtime::matching::VectorMatcher;
    use crate::uar::runtime::skills::SkillRegistry;
    use crate::uar::security::claims::{UserClaims, UserContext};

    struct Fixture {
        session: ActorThreadSession,
        provider: Arc<SurrealDbProvider>,
        host: surrealdb::Surreal<surrealdb::engine::any::Any>,
        directory: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> anyhow::Result<Self> {
            let directory = tempfile::tempdir()?;
            let endpoint = format!(
                "surrealkv://{}",
                directory.path().join("actor-ack.db").display()
            );
            let host = surrealdb::engine::any::connect(&endpoint).await?;
            host.use_ns("production-readiness")
                .use_db("actor-ack")
                .await?;
            let provider = Arc::new(
                SurrealDbProvider::from_existing_client(
                    host.clone(),
                    HostSurrealBackend::SurrealKv,
                )
                .await?,
            );
            // This host-only persistence fixture never dispatches a model or
            // authenticates over HTTP. Its synthetic trusted-host identity is
            // namespace data, not a minted credential or admission bypass.
            let user = UserContext {
                user_id: "actor-ack-owner".to_owned(),
                tenant_id: None,
                authority: None,
                host_authority: None,
                claims: UserClaims {
                    sub: "actor-ack-owner".to_owned(),
                    name: None,
                    roles: None,
                    tenant_id: None,
                    uar_instance_id: None,
                    exp: usize::MAX,
                },
            };
            let owner =
                crate::uar::runtime::actor::messages::ActorOwner::from_verified_context(&user)?;
            let manager = Arc::new(
                RunManager::new(
                    LlmConfig::default(),
                    Arc::new(crate::mcp::registry::McpRegistry::new_empty()),
                    crate::session::SessionStore::new(),
                    Arc::new(tokio::sync::RwLock::new(SkillRegistry::default())),
                    Arc::new(VectorMatcher::new(
                        Arc::new(
                            crate::uar::rag::embeddings::swappable::SwappableEmbeddingBackend::new(
                                Arc::new(
                                    crate::uar::rag::embeddings::UnavailableEmbeddingBackend::new(
                                        384,
                                        "actor persistence fixture does not embed or dispatch",
                                    ),
                                ),
                            ),
                        ),
                        0.75,
                    )),
                    None,
                )
                .await,
            );
            let (state, _receiver) = watch::channel(None);
            let session = ActorThreadSession::new(
                owner,
                crate::uar::defaults::default_agent(),
                "actor-ack-session".to_owned(),
                manager,
                provider.clone(),
                CancellationToken::new(),
                state,
                Arc::new(tokio::sync::Mutex::new(None)),
            );
            Ok(Self {
                session,
                provider,
                host,
                directory,
            })
        }

        fn root(&self) -> anyhow::Result<AgentThread> {
            Ok(AgentThread::root(
                self.session.owner.user_id().to_owned(),
                "default-agent".to_owned(),
                uuid::Uuid::new_v4().to_string(),
            )?)
        }

        async fn rows(&self) -> anyhow::Result<Vec<PersistedAgentThread>> {
            let mut response = self
                .host
                .query("SELECT VALUE data FROM agent_threads;")
                .await?
                .check()?;
            let rows: Vec<String> = response.take(0)?;
            rows.iter()
                .map(|row| serde_json::from_str(row).map_err(anyhow::Error::from))
                .collect()
        }

        async fn close(self) -> anyhow::Result<()> {
            let manager = Arc::clone(&self.session.manager);
            drop(self.session);
            let manager_close = manager.shutdown_lifecycle().await;
            let facade_close = self.provider.close_scope().await;
            let engine_close = self.host.shutdown().await;
            drop(self.directory);
            anyhow::ensure!(
                manager_close.released,
                "fixture manager did not release: {manager_close:?}"
            );
            anyhow::ensure!(
                facade_close.scope_released && facade_close.failure.is_none(),
                "fixture facade did not release: {facade_close:?}"
            );
            engine_close?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn lost_committed_actor_ack_reconciles_exact_root_and_update_without_rewriting()
    -> anyhow::Result<()> {
        let mut fixture = Fixture::new().await?;
        let outcome: anyhow::Result<()> = async {
            let root = fixture.root()?;
            fixture.session.inject_lost_persist_ack();
            let committed = fixture.session.persist(root).await?;
            anyhow::ensure!(
                committed.revision == 0 && fixture.session.uncertain.is_none(),
                "exact committed root was not reconciled"
            );
            anyhow::ensure!(
                fixture.rows().await? == vec![committed.clone()],
                "root acknowledgement loss created a duplicate or different record"
            );
            let mut terminal = committed.thread.clone();
            terminal.status = super::super::AgentThreadStatus::Completed;
            terminal.result = Some(AgentThreadResult::Completed {
                output: "owned synthetic result".to_owned(),
            });
            terminal.updated_at = chrono::Utc::now();
            fixture.session.inject_lost_persist_ack();
            let updated = fixture.session.persist(terminal).await?;
            anyhow::ensure!(
                updated.revision == 1 && fixture.session.uncertain.is_none(),
                "readback must not turn an acknowledged update into a second revision"
            );
            anyhow::ensure!(
                fixture.rows().await? == vec![updated],
                "lost update acknowledgement rewrote or duplicated the stored transition"
            );
            Ok(())
        }
        .await;
        let cleanup = fixture.close().await;
        outcome?;
        cleanup
    }

    #[tokio::test]
    async fn missing_or_stale_actor_readback_keeps_uncertainty_and_refuses_another_write()
    -> anyhow::Result<()> {
        let mut fixture = Fixture::new().await?;
        let outcome: anyhow::Result<()> = async {
            let root = fixture.root()?;
            fixture.session.uncertain = Some(agent_threads::new_root(
                fixture.session.owner.user_id(),
                &root,
            )?);
            anyhow::ensure!(
                fixture.session.reconcile_exact().await.is_err(),
                "absent row cannot prove rollback or commit"
            );
            anyhow::ensure!(
                fixture.session.persist(root.clone()).await.is_err(),
                "uncertainty must prevent another write"
            );
            anyhow::ensure!(
                fixture.rows().await?.is_empty(),
                "absent readback must not trigger a blind mutation"
            );
            // Establish the old committed snapshot through the actual provider,
            // then present an uncertain next revision without fabricating it in
            // the store. Production exact readback must reject that old row.
            let old = fixture
                .provider
                .create_agent_root(fixture.session.owner.user_id(), &root)
                .await?;
            fixture.session.current = Some(old.clone());
            let mut terminal = old.thread.clone();
            terminal.status = super::super::AgentThreadStatus::Completed;
            terminal.result = Some(AgentThreadResult::Completed {
                output: "not committed".to_owned(),
            });
            terminal.updated_at = chrono::Utc::now();
            fixture.session.uncertain = Some(agent_threads::next_record(
                fixture.session.owner.user_id(),
                &old,
                old.revision,
                &terminal,
            )?);
            anyhow::ensure!(
                fixture.session.reconcile_exact().await.is_err(),
                "older revision cannot settle the uncertain transition"
            );
            anyhow::ensure!(
                fixture.session.uncertain.is_some(),
                "stale readback must keep the liability visible"
            );
            anyhow::ensure!(
                fixture.session.persist(terminal).await.is_err(),
                "stale readback must not authorize retry"
            );
            anyhow::ensure!(
                fixture.rows().await? == vec![old],
                "uncertain update changed the real store"
            );
            Ok(())
        }
        .await;
        let cleanup = fixture.close().await;
        outcome?;
        cleanup
    }
}
