//! Resumable client-side ownership of one remote task. The trusted host must
//! retain this object until settlement; dropping a waiter borrows, rather than
//! destroys, its in-flight mutation. No background task is detached here.

use std::pin::Pin;

use tokio_util::sync::CancellationToken;

use super::{
    client::{A2AClient, A2ATaskStream},
    contract::UarDelegationContract,
    types::{Message, Task, TaskState},
};

type Request = Pin<Box<dyn Future<Output = anyhow::Result<Task>> + Send>>;
type Admission = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;
type StreamRequest = Pin<Box<dyn Future<Output = (Option<A2ATaskStream>, anyhow::Result<Task>)> + Send>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestKind {
    Send,
    Stream,
    Resume,
    Cancel,
    Reconcile,
}

/// A failed receipt never proves that the peer stopped executing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum A2AExecutionError {
    #[error("A2A task cancelled before sending")]
    NotStarted,
    #[error("A2A message was not submitted")]
    NotDispatched,
    #[error("A2A peer rejected before dispatch: {0}")]
    UnsupportedPeer(String),
    #[error("A2A event stream is unavailable; exact-task reconciliation is required")]
    StreamUnavailable,
    #[error("A2A task creation is unconfirmed; the send must not be replayed")]
    CreationUnconfirmed,
    #[error("A2A task cleanup is unconfirmed")]
    CleanupUnconfirmed,
}

/// Exact endpoint/client/task binding retained by the calling host. This owns
/// protocol progress, not authorization, child persistence or a root budget.
///
/// `execute` and `cancel_and_wait` can be dropped and resumed on the same object.
/// The owner must keep the object and drive cleanup: dropping the object itself
/// cannot perform async cleanup and does not prove that remote work has stopped.
pub struct A2ATaskExecution {
    client: A2AClient,
    endpoint: String,
    cancellation: CancellationToken,
    message: Option<Message>,
    contract: Option<UarDelegationContract>,
    task_id: Option<String>,
    context_id: Option<String>,
    pending: Option<(RequestKind, Request)>,
    send_gate: Option<crate::uar::runtime::cost_budget::RemoteSendGate>,
    admission: Option<Admission>,
    admitted: bool,
    stream: Option<A2ATaskStream>,
    stream_request: Option<StreamRequest>,
    task: Option<Task>,
    outcome: Option<Result<Task, A2AExecutionError>>,
    cleanup_attempted: bool,
    cleanup_confirmed: bool,
}

impl std::fmt::Debug for A2ATaskExecution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2ATaskExecution")
            .field("task_id", &self.task.as_ref().map(|task| &task.id))
            .field("cleanup_confirmed", &self.cleanup_confirmed())
            .finish_non_exhaustive()
    }
}

impl A2ATaskExecution {
    pub(super) fn new(
        client: A2AClient,
        endpoint: String,
        message: Message,
        contract: Option<UarDelegationContract>,
        task_id: Option<String>,
        context_id: Option<String>,
        parent: &CancellationToken,
    ) -> Self {
        Self {
            client,
            endpoint,
            cancellation: parent.child_token(),
            message: Some(message),
            contract,
            task_id,
            context_id,
            pending: None,
            send_gate: None,
            admission: None,
            admitted: false,
            stream: None,
            stream_request: None,
            task: None,
            outcome: None,
            cleanup_attempted: false,
            cleanup_confirmed: false,
        }
    }

    pub(super) fn for_cleanup(
        client: A2AClient,
        endpoint: String,
        contract: UarDelegationContract,
        task_id: String,
        context_id: String,
        parent: &CancellationToken,
    ) -> Self {
        Self {
            client,
            endpoint,
            cancellation: parent.child_token(),
            message: None,
            contract: Some(contract),
            task_id: Some(task_id),
            context_id: Some(context_id),
            pending: None,
            send_gate: None,
            admission: None,
            admitted: false,
            stream: None,
            stream_request: None,
            task: None,
            outcome: None,
            cleanup_attempted: false,
            cleanup_confirmed: false,
        }
    }

    pub(crate) fn bind_send_reservation(&mut self, reservation: &crate::uar::runtime::cost_budget::RemoteBudgetReservation) {
        self.send_gate = Some(reservation.send_gate(self.cancellation.clone()));
    }

    /// Last exact task receipt. Working/input-required are not completion.
    pub fn snapshot(&self) -> Option<&Task> {
        self.task.as_ref()
    }

    /// Whether the peer confirmed a terminal state, or no send was started.
    /// This is a protocol receipt, not attestation of a remote server's internals.
    pub fn cleanup_confirmed(&self) -> bool {
        self.cleanup_confirmed
    }

    /// Whether execution produced a terminal task receipt. A reusable remote
    /// actor can still be open after this becomes true.
    pub fn terminal_confirmed(&self) -> bool {
        matches!(&self.outcome, Some(Ok(_)))
    }

    fn request(&mut self, kind: RequestKind, task_id: String) {
        if kind == RequestKind::Cancel {
            self.cleanup_attempted = true;
        }
        let client = self.client.clone();
        let endpoint = self.endpoint.clone();
        let contract = self.contract.clone();
        self.pending = Some((
            kind,
            Box::pin(async move {
                match (kind, contract.as_ref()) {
                    (RequestKind::Cancel, Some(contract)) => {
                        client
                            .cancel_governed_task_receipt(&endpoint, &task_id, contract)
                            .await
                    }
                    (RequestKind::Cancel, None) => {
                        client.cancel_task_receipt(&endpoint, &task_id).await
                    }
                    (_, Some(contract)) => {
                        client
                            .get_governed_task(&endpoint, &task_id, contract)
                            .await
                    }
                    (_, None) => client.get_task(&endpoint, &task_id).await,
                }
            }),
        ));
    }

    /// Drive only the mutation that creates or continues the remote task and
    /// return its authenticated identity receipt. The request future remains
    /// owned by this object if the caller stops waiting.
    pub async fn start(&mut self) -> Result<Task, A2AExecutionError> {
        loop {
            if let Some(task) = &self.task {
                return Ok(task.clone());
            }
            if let Some(outcome) = &self.outcome {
                return outcome.clone();
            }
            if !self.admitted {
                if self.admission.is_none() {
                    let client = self.client.clone();
                    let endpoint = self.endpoint.clone();
                    self.admission = Some(Box::pin(async move { client.require_streaming_peer(&endpoint).await.map(|_| ()).map_err(Into::into) }));
                }
                let result = tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => {
                        self.admission = None;
                        self.cleanup_confirmed = self.task_id.is_none();
                        self.outcome = Some(Err(if self.cleanup_confirmed { A2AExecutionError::NotStarted } else { A2AExecutionError::CleanupUnconfirmed }));
                        continue;
                    },
                    result = async { self.admission.as_mut().ok_or_else(|| anyhow::anyhow!("missing peer discovery"))?.await } => result,
                };
                self.admission = None;
                match result {
                    Ok(()) => self.admitted = true,
                    Err(error) => {
                        self.cleanup_confirmed = self.task_id.is_none();
                        self.outcome = Some(Err(A2AExecutionError::UnsupportedPeer(error.to_string())));
                        continue;
                    }
                }
            }
            if self.pending.is_none() {
                let Some(message) = self.message.take() else {
                    self.outcome = Some(Err(A2AExecutionError::CreationUnconfirmed));
                    continue;
                };
                if self.cancellation.is_cancelled() {
                    self.cleanup_confirmed = self.task_id.is_none();
                    self.outcome = Some(Err(if self.cleanup_confirmed { A2AExecutionError::NotStarted } else { A2AExecutionError::CleanupUnconfirmed }));
                    continue;
                }
                let client = self.client.clone();
                let endpoint = self.endpoint.clone();
                let contract = self.contract.clone();
                let task_id = self.task_id.clone();
                let context_id = self.context_id.clone();
                let send_gate = self.send_gate.clone();
                self.pending = Some((
                    RequestKind::Send,
                    Box::pin(async move {
                        match contract.as_ref() {
                            Some(contract) => {
                                client
                                    .send_governed_message(
                                        &endpoint,
                                        &message,
                                        contract,
                                        task_id.as_deref(),
                                        context_id.as_deref(),
                                        send_gate.as_ref(),
                                    )
                                    .await
                            }
                            None => client.send_message(&endpoint, &message).await,
                        }
                    }),
                ));
            }
            let Some((kind, request)) = self.pending.as_mut() else {
                continue;
            };
            debug_assert!(*kind == RequestKind::Send);
            let result = if let Some(gate) = &self.send_gate {
                tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => {
                        if gate.withdraw_unsent() {
                            Err(anyhow::anyhow!("A2A message withdrawn before submission"))
                        } else {
                            // Transport already owns the frame. Keep the exact
                            // outstanding request to receive the peer task ID.
                            request.as_mut().await
                        }
                    }
                    result = request.as_mut() => result,
                }
            } else {
                request.await
            };
            self.pending = None;
            if self.send_gate.as_ref().is_some_and(|gate| gate.withdraw_unsent()) {
                // Even an early HTTP response cannot establish a remote task
                // for a command whose frame was never accepted by transport.
                self.cleanup_confirmed = self.task_id.is_none();
                self.outcome = Some(Err(if !self.cleanup_confirmed {
                    A2AExecutionError::CleanupUnconfirmed
                } else if self.cancellation.is_cancelled() {
                    A2AExecutionError::NotStarted
                } else {
                    A2AExecutionError::NotDispatched
                }));
                continue;
            }
            match result {
                Ok(task) => {
                    let cleanup_unconfirmed = task.cleanup_unconfirmed();
                    let terminal = matches!(
                        task.status.state,
                        TaskState::Completed | TaskState::Canceled | TaskState::Failed
                    ) && !cleanup_unconfirmed;
                    if cleanup_unconfirmed {
                        self.cancellation.cancel();
                    }
                    self.task_id = Some(task.id.clone());
                    self.context_id = task.context_id.clone();
                    self.task = Some(task.clone());
                    if terminal && !self.cancellation.is_cancelled() {
                        self.stream = None;
                        self.outcome = Some(Ok(task.clone()));
                    }
                    return Ok(task);
                }
                Err(_) => {
                    self.outcome = Some(Err(if self.task_id.is_some() {
                        A2AExecutionError::CleanupUnconfirmed
                    } else {
                        A2AExecutionError::CreationUnconfirmed
                    }));
                }
            }
        }
    }

    /// Drive this task to a terminal receipt, propagating parent cancellation.
    ///
    /// A pending send is allowed to return its task ID before cancellation is
    /// sent. A pending cancel is likewise retained. A read-only subscription may
    /// be interrupted. Elapsed time and stream EOF are never completion receipts.
    ///
    /// # Errors
    /// A lost send response retains creation uncertainty without replaying it.
    /// A failed/active cancel receipt gets one read-only reconciliation; absent
    /// terminal evidence remains unconfirmed instead of reporting cancellation.
    pub async fn execute(&mut self) -> Result<Task, A2AExecutionError> {
        if self.task.is_none() && self.message.is_some() {
            self.start().await?;
        }
        loop {
            if let Some(outcome) = &self.outcome {
                return outcome.clone();
            }
            let (kind, result) = if self.pending.is_none() && !self.cancellation.is_cancelled() {
                let Some(task) = self.task.clone() else {
                    self.outcome = Some(Err(A2AExecutionError::CreationUnconfirmed));
                    continue;
                };
                if self.stream_request.is_none() {
                    let client = self.client.clone();
                    let endpoint = self.endpoint.clone();
                    let contract = self.contract.clone();
                    let stream = self.stream.take();
                    self.stream_request = Some(Box::pin(async move {
                        let mut stream = match stream {
                            Some(stream) => stream,
                            None => match client.subscribe_task(&endpoint, task, contract).await {
                                Ok(stream) => stream,
                                Err(error) => return (None, Err(error)),
                            },
                        };
                        let result = stream.next_task().await;
                        (Some(stream), result)
                    }));
                }
                let (stream, result) = tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => {
                        self.stream_request = None;
                        self.stream = None;
                        continue;
                    },
                    result = async {
                        match self.stream_request.as_mut() {
                            Some(request) => request.await,
                            None => (None, Err(anyhow::anyhow!("missing A2A subscription"))),
                        }
                    } => result,
                };
                self.stream_request = None;
                self.stream = stream;
                (RequestKind::Stream, result)
            } else {
                if self.pending.is_none() {
                    if let Some(id) = self.task.as_ref().map(|task| task.id.clone()).or_else(|| self.task_id.clone()) {
                        self.request(RequestKind::Cancel, id);
                    } else {
                        self.outcome = Some(Err(A2AExecutionError::CreationUnconfirmed));
                        continue;
                    }
                }
                let Some((kind, request)) = self.pending.as_mut() else { continue; };
                (*kind, request.await)
            };
            // Consume a completed future and publish its receipt before any
            // other await. A cancelled waiter must never poll it a second time.
            self.pending = None;
            match result {
                Ok(task) => {
                    if super::client::validate_binding(&task, self.task_id.as_deref(), self.context_id.as_deref()).is_err() {
                        self.outcome = Some(Err(if matches!(kind, RequestKind::Cancel | RequestKind::Reconcile) {
                            A2AExecutionError::CleanupUnconfirmed
                        } else { A2AExecutionError::StreamUnavailable }));
                        continue;
                    }
                    // UAR can finish the execution as failed while retaining
                    // unresolved cleanup. That is not a settlement receipt.
                    let cleanup_unconfirmed = task.cleanup_unconfirmed();
                    let terminal = matches!(
                        task.status.state,
                        TaskState::Completed | TaskState::Canceled | TaskState::Failed
                    ) && !cleanup_unconfirmed;
                    if cleanup_unconfirmed {
                        self.cancellation.cancel();
                    }
                    self.task = Some(task.clone());
                    if terminal {
                        self.stream = None;
                        let close_marker = task
                            .metadata
                            .get(super::contract::UAR_CLEANUP_CLOSED_METADATA)
                            .and_then(serde_json::Value::as_bool)
                            == Some(true);
                        let direct_close = kind == RequestKind::Cancel
                            && (self.contract.is_none() || close_marker);
                        let reconciled_close = kind == RequestKind::Reconcile && close_marker;
                        if direct_close || reconciled_close {
                            self.cleanup_confirmed = true;
                            self.outcome = Some(Ok(task));
                        } else if matches!(kind, RequestKind::Cancel | RequestKind::Reconcile) {
                            self.outcome = Some(Err(A2AExecutionError::CleanupUnconfirmed));
                        } else if self.cancellation.is_cancelled() {
                            self.request(RequestKind::Cancel, task.id);
                        } else {
                            // A concurrent completion is not relabelled cancelled.
                            self.outcome = Some(Ok(task));
                        }
                    } else if kind == RequestKind::Reconcile {
                        self.outcome = Some(Err(A2AExecutionError::CleanupUnconfirmed));
                    } else if kind == RequestKind::Cancel {
                        self.request(RequestKind::Reconcile, task.id);
                    }
                }
                Err(_) => match kind {
                    RequestKind::Send => {
                        self.outcome = Some(Err(if self.task_id.is_some() {
                            A2AExecutionError::CleanupUnconfirmed
                        } else {
                            A2AExecutionError::CreationUnconfirmed
                        }))
                    }
                    RequestKind::Reconcile => {
                        self.outcome = Some(Err(A2AExecutionError::CleanupUnconfirmed));
                    }
                    RequestKind::Stream | RequestKind::Resume => {
                        self.stream = None;
                        self.outcome = Some(Err(A2AExecutionError::StreamUnavailable));
                    }
                    RequestKind::Cancel => {
                        if let Some(task_id) = self
                            .task
                            .as_ref()
                            .map(|task| task.id.clone())
                            .or_else(|| self.task_id.clone())
                        {
                            self.request(RequestKind::Reconcile, task_id);
                        } else {
                            self.outcome = Some(Err(A2AExecutionError::CreationUnconfirmed));
                        }
                    }
                },
            }
        }
    }

    /// Explicitly reconcile one interrupted stream against the same task, then
    /// subscribe again. This never sends a message or replays a continuation.
    pub async fn reconnect_and_wait(&mut self) -> Result<Task, A2AExecutionError> {
        if matches!(self.outcome, Some(Err(A2AExecutionError::StreamUnavailable))) {
            if let Some(id) = self.task_id.clone() {
                self.stream = None;
                self.stream_request = None;
                self.request(RequestKind::Resume, id);
                self.outcome = None;
            }
        }
        self.execute().await
    }

    /// Request cleanup and await its receipt on this exact binding. A repeated
    /// cleanup after uncertainty only reads status; it never replays a mutation.
    ///
    /// # Errors
    /// Retains unknown creation or cleanup. The owner must not remove this
    /// operation from its registry while `cleanup_confirmed()` is false.
    pub async fn cancel_and_wait(&mut self) -> Result<Task, A2AExecutionError> {
        self.cancellation.cancel();
        if self.cleanup_confirmed {
            return self
                .outcome
                .clone()
                .unwrap_or(Err(A2AExecutionError::NotStarted));
        }
        if matches!(
            self.outcome,
            Some(Ok(_)) | Some(Err(A2AExecutionError::CleanupUnconfirmed | A2AExecutionError::StreamUnavailable | A2AExecutionError::UnsupportedPeer(_)))
        ) {
            if let Some(task_id) = self
                .task
                .as_ref()
                .map(|task| task.id.clone())
                .or_else(|| self.task_id.clone())
            {
                self.request(
                    if self.cleanup_attempted {
                        RequestKind::Reconcile
                    } else {
                        RequestKind::Cancel
                    },
                    task_id,
                );
                self.outcome = None;
            }
        } else if self.outcome.is_none()
            && self.task.is_none()
            && self.message.is_none()
            && let Some(task_id) = self.task_id.clone()
        {
            self.request(
                if self.cleanup_attempted {
                    RequestKind::Reconcile
                } else {
                    RequestKind::Cancel
                },
                task_id,
            );
        }
        self.execute().await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, header::AUTHORIZATION},
        routing::{get, post},
        response::{IntoResponse, Response},
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::uar::api::a2a::contract::{
        UAR_CLEANUP_CLOSED_METADATA, UAR_DELEGATION_ACK_METADATA, UAR_DELEGATION_CONTRACT_METADATA,
        UAR_DELEGATION_CONTRACT_VERSION, UarDelegationAcknowledgement, UarUsageGrant,
    };
    use crate::uar::context::ContextStrategy;
    use crate::uar::domain::artifact::ToolExecutionMode;
    use crate::uar::domain::policy::{
        ChatMode, ModelRoute, ResourceSelection, RunPolicy, SelectionMode, ToolApprovalPolicy,
    };
    use crate::uar::runtime::thread::policy_intersection::{SandboxPermissions, ThreadBudgets};

    #[derive(Default)]
    struct PeerState {
        methods: Vec<String>,
        cancelled_task_ids: Vec<String>,
        authorization_headers: Vec<String>,
        contracts: HashMap<String, UarDelegationContract>,
        endpoint: String,
        streaming: bool,
        end_stream_early: bool,
    }

    async fn peer(
        State(state): State<Arc<Mutex<PeerState>>>,
        headers: HeaderMap,
        Json(request): Json<Value>,
    ) -> Response {
        let request_id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let authorization = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();

        let result = match method {
            "SendMessage" => {
                let contract = serde_json::from_value::<UarDelegationContract>(
                    request["params"]["metadata"][UAR_DELEGATION_CONTRACT_METADATA].clone(),
                )
                .expect("governed send carries a valid UAR delegation contract");
                let task_id = format!("task-{}", contract.child_thread_id);
                let task = peer_task(&task_id, TaskState::Working, &contract, false);
                let mut state = state.lock().expect("peer state lock");
                state.methods.push(method.to_owned());
                state.authorization_headers.push(authorization);
                state.contracts.insert(task_id, contract);
                json!({"task": wire_task(&task)})
            }
            "CancelTask" => {
                let task_id = request["params"]["id"]
                    .as_str()
                    .expect("cancel carries a task id")
                    .to_owned();
                let mut state = state.lock().expect("peer state lock");
                state.methods.push(method.to_owned());
                state.cancelled_task_ids.push(task_id.clone());
                state.authorization_headers.push(authorization);
                let contract = state
                    .contracts
                    .get(&task_id)
                    .expect("cancel targets a task created by this peer")
                    .clone();
                wire_task(&peer_task(&task_id, TaskState::Canceled, &contract, true))
            }
            "GetTask" => {
                let task_id = request["params"]["id"].as_str().expect("snapshot task identity");
                let mut peer = state.lock().expect("peer state lock");
                peer.methods.push(method.to_owned());
                let contract = peer.contracts.get(task_id).expect("known task");
                wire_task(&peer_task(task_id, TaskState::Working, contract, false))
            }
            "SubscribeToTask" => {
                let task_id = request["params"]["id"].as_str().expect("subscription has task identity");
                let mut peer = state.lock().expect("peer state lock");
                peer.methods.push(method.to_owned());
                let contract = peer.contracts.get(task_id).expect("subscription binds existing task");
                let working = peer_task(task_id, TaskState::Working, contract, false);
                let completed = peer_task(task_id, TaskState::Completed, contract, false);
                let mut events = vec![json!({"jsonrpc": "2.0", "id": request_id, "result": {"task": wire_task(&working)}})];
                if !peer.end_stream_early {
                    events.push(json!({"jsonrpc": "2.0", "id": request_id, "result": {"statusUpdate": {
                        "taskId": task_id, "contextId": working.context_id,
                        "status": {"state": "TASK_STATE_COMPLETED"}, "metadata": completed.metadata,
                    }}}));
                }
                return axum::response::Sse::new(futures::stream::iter(events.into_iter().map(|event| {
                    Ok::<_, std::convert::Infallible>(axum::response::sse::Event::default().data(event.to_string()))
                }))).into_response();
            }
            _ => panic!("unexpected A2A method: {method}"),
        };

        Json(json!({"jsonrpc": "2.0", "id": request_id, "result": result})).into_response()
    }

    async fn card(State(state): State<Arc<Mutex<PeerState>>>) -> Json<Value> {
        let state = state.lock().expect("peer state lock");
        Json(json!({"capabilities": {"streaming": state.streaming}, "supportedInterfaces": [{
            "url": state.endpoint, "protocolBinding": "JSONRPC", "protocolVersion": "1.0",
        }]}))
    }

    fn wire_task(task: &Task) -> Value {
        json!({"id": task.id, "contextId": task.context_id, "metadata": task.metadata,
            "status": {"state": match task.status.state {
                TaskState::Working => "TASK_STATE_WORKING", TaskState::Completed => "TASK_STATE_COMPLETED",
                TaskState::Canceled => "TASK_STATE_CANCELED", _ => panic!("unexpected fixture state"),
            }}})
    }

    fn peer_task(
        task_id: &str,
        state: TaskState,
        contract: &UarDelegationContract,
        cleanup_closed: bool,
    ) -> Task {
        let mut metadata = HashMap::from([(
            UAR_DELEGATION_ACK_METADATA.to_owned(),
            serde_json::to_value(
                UarDelegationAcknowledgement::for_contract(contract, Some(task_id.to_owned()))
                    .expect("delegation acknowledgement is valid"),
            )
            .expect("delegation acknowledgement serializes"),
        )]);
        if cleanup_closed {
            metadata.insert(UAR_CLEANUP_CLOSED_METADATA.to_owned(), json!(true));
        }
        Task {
            id: task_id.to_owned(),
            context_id: Some(format!("context-{task_id}")),
            status: super::super::types::TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            history: Vec::new(),
            artifacts: Vec::new(),
            metadata,
        }
    }

    fn contract(child_thread_id: &str) -> UarDelegationContract {
        let none = ResourceSelection {
            mode: SelectionMode::None,
            ..ResourceSelection::default()
        };
        UarDelegationContract {
            version: UAR_DELEGATION_CONTRACT_VERSION,
            source_instance_id: "source-uar".to_owned(),
            target_instance_id: "target-uar".to_owned(),
            owner_id: "owner".to_owned(),
            root_run_id: "root-run".to_owned(),
            parent_thread_id: "root-thread".to_owned(),
            child_thread_id: child_thread_id.to_owned(),
            target_agent_id: "peer-agent".to_owned(),
            policy: RunPolicy {
                chat_mode: Some(ChatMode::Agent),
                agent_id: Some("peer-agent".to_owned()),
                model: Some(ModelRoute {
                    provider_id: "peer-provider".to_owned(),
                    model_id: "peer-model".to_owned(),
                }),
                skills: none.clone(),
                tools: none.clone(),
                mcp_servers: none.clone(),
                presentations: none.clone(),
                knowledge_bases: none,
                memory_enabled: Some(false),
                prompt_caching_enabled: Some(false),
                context_strategy: Some(ContextStrategy::Auto),
                tool_approval: ToolApprovalPolicy::Auto,
                ..RunPolicy::default()
            }
            .into(),
            budgets: ThreadBudgets::default(),
            usage_grant: UarUsageGrant::default(),
            sandbox: SandboxPermissions {
                execution_mode: ToolExecutionMode::Direct,
                network_enabled: true,
                filesystem: BTreeMap::new(),
                environment: BTreeSet::new(),
            },
            presentation_negotiation: None,
        }
    }

    #[tokio::test]
    async fn root_cancellation_cancels_every_child_and_sends_peer_tasks_cancel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("peer listener binds");
        let endpoint = format!("http://{}/", listener.local_addr().expect("peer address"));
        let state = Arc::new(Mutex::new(PeerState { endpoint: endpoint.clone(), streaming: true, ..PeerState::default() }));
        let peer_state = Arc::clone(&state);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/", post(peer))
                    .route("/.well-known/agent-card.json", get(card)).with_state(peer_state),
            )
            .await
            .expect("peer server runs");
        });

        let root = CancellationToken::new();
        let local_child_a = root.child_token();
        let local_child_b = root.child_token();
        let client = A2AClient::new().with_bearer_token("peer-token");
        let mut remote_child_a = client
            .governed_task_execution(
                endpoint.clone(),
                Message::user_text("delegate a"),
                contract("child-a"),
                &root,
            )
            .expect("first governed child binds");
        let mut remote_child_b = client
            .governed_task_execution(
                endpoint,
                Message::user_text("delegate b"),
                contract("child-b"),
                &root,
            )
            .expect("second governed child binds");

        assert_eq!(
            remote_child_a
                .start()
                .await
                .expect("first peer task starts")
                .status
                .state,
            TaskState::Working
        );
        assert_eq!(
            remote_child_b
                .start()
                .await
                .expect("second peer task starts")
                .status
                .state,
            TaskState::Working
        );

        root.cancel();
        assert!(local_child_a.is_cancelled());
        assert!(local_child_b.is_cancelled());
        let (receipt_a, receipt_b) =
            tokio::join!(remote_child_a.execute(), remote_child_b.execute());
        assert_eq!(
            receipt_a
                .expect("first peer confirms cancellation")
                .status
                .state,
            TaskState::Canceled
        );
        assert_eq!(
            receipt_b
                .expect("second peer confirms cancellation")
                .status
                .state,
            TaskState::Canceled
        );
        assert!(remote_child_a.cleanup_confirmed());
        assert!(remote_child_b.cleanup_confirmed());

        let state = state.lock().expect("peer state lock");
        assert_eq!(
            state
                .methods
                .iter()
                .filter(|method| method.as_str() == "SendMessage")
                .count(),
            2
        );
        assert_eq!(
            state
                .methods
                .iter()
                .filter(|method| method.as_str() == "CancelTask")
                .count(),
            2
        );
        let mut cancelled_task_ids = state.cancelled_task_ids.clone();
        cancelled_task_ids.sort();
        assert_eq!(
            cancelled_task_ids,
            vec!["task-child-a".to_owned(), "task-child-b".to_owned()]
        );
        assert!(
            state
                .authorization_headers
                .iter()
                .all(|header| header == "Bearer peer-token")
        );
        drop(state);

        server.abort();
        let _ = server.await;
    }
    async fn fixture(streaming: bool, end_stream_early: bool) -> (String, Arc<Mutex<PeerState>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("listener binds");
        let endpoint = format!("http://{}/", listener.local_addr().expect("peer address"));
        let state = Arc::new(Mutex::new(PeerState { endpoint: endpoint.clone(), streaming, end_stream_early, ..PeerState::default() }));
        let app = Router::new().route("/", post(peer)).route("/.well-known/agent-card.json", get(card)).with_state(Arc::clone(&state));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("peer server"); });
        (endpoint, state, server)
    }

    #[tokio::test]
    async fn unsupported_peer_has_no_dispatch_or_cleanup_obligation() {
        let (endpoint, state, server) = fixture(false, false).await;
        let parent = CancellationToken::new();
        let mut execution = A2AClient::new().with_bearer_token("peer-token")
            .governed_task_execution(endpoint, Message::user_text("delegate"), contract("unsupported"), &parent).expect("binding");
        assert!(matches!(execution.start().await, Err(A2AExecutionError::UnsupportedPeer(_))));
        assert!(execution.cleanup_confirmed());
        assert!(state.lock().expect("peer state").methods.is_empty());
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn terminal_stream_receipt_completes_without_status_poll() {
        let (endpoint, state, server) = fixture(true, false).await;
        let parent = CancellationToken::new();
        let mut execution = A2AClient::new().with_bearer_token("peer-token")
            .governed_task_execution(endpoint, Message::user_text("delegate"), contract("streamed"), &parent).expect("binding");
        assert_eq!(execution.execute().await.expect("terminal receipt").status.state, TaskState::Completed);
        assert!(execution.terminal_confirmed());
        assert!(!execution.cleanup_confirmed());
        assert_eq!(state.lock().expect("peer state").methods, ["SendMessage", "SubscribeToTask"]);
        assert_eq!(execution.cancel_and_wait().await.expect("closed receipt").status.state, TaskState::Canceled);
        assert!(execution.cleanup_confirmed());
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn stream_eof_retains_task_and_does_not_replay_send() {
        let (endpoint, state, server) = fixture(true, true).await;
        let parent = CancellationToken::new();
        let mut execution = A2AClient::new().with_bearer_token("peer-token")
            .governed_task_execution(endpoint, Message::user_text("delegate"), contract("interrupted"), &parent).expect("binding");
        assert!(matches!(execution.execute().await, Err(A2AExecutionError::StreamUnavailable)));
        assert_eq!(execution.snapshot().expect("retained receipt").id, "task-interrupted");
        assert!(!execution.terminal_confirmed());
        assert!(!execution.cleanup_confirmed());
        assert_eq!(state.lock().expect("peer state").methods, ["SendMessage", "SubscribeToTask"]);
        execution.cancel_and_wait().await.expect("cleanup receipt");
        assert!(execution.cleanup_confirmed());
        assert_eq!(state.lock().expect("peer state").methods, ["SendMessage", "SubscribeToTask", "CancelTask"]);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn explicit_reconnect_reconciles_exact_task_without_replaying_mutation() {
        let (endpoint, state, server) = fixture(true, true).await;
        let parent = CancellationToken::new();
        let mut execution = A2AClient::new().with_bearer_token("peer-token")
            .governed_task_execution(endpoint, Message::user_text("delegate"), contract("reconnect"), &parent).expect("binding");
        assert!(matches!(execution.execute().await, Err(A2AExecutionError::StreamUnavailable)));
        state.lock().expect("peer state").end_stream_early = false;
        assert_eq!(execution.reconnect_and_wait().await.expect("terminal receipt").id, "task-reconnect");
        assert_eq!(state.lock().expect("peer state").methods,
            ["SendMessage", "SubscribeToTask", "GetTask", "SubscribeToTask"]);
        execution.cancel_and_wait().await.expect("cleanup receipt");
        server.abort();
        let _ = server.await;
    }

}
