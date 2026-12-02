//! LLM orchestrator with tool loop execution.
//!
//! The orchestrator manages the complete lifecycle of an LLM interaction:
//! 1. Send user message to the LLM
//! 2. Stream the response, detecting tool calls
//! 3. Execute tool calls via MCP
//! 4. Feed tool results back to the LLM
//! 5. Repeat until the model produces a final response
//!
//! # Example
//!
//! ```rust,ignore
//! use universal_agent_runtime::config::LlmConfig;
//! use universal_agent_runtime::llm::Orchestrator;
//! use universal_agent_runtime::mcp::registry::McpRegistry;
//! use universal_agent_runtime::uar::runtime::native_skill::NativeSkillRegistry;
//!
//! let llm_config = LlmConfig::default();
//! let mcp = McpRegistry::load_from_file("mcp.json").await?;
//! let native_skills = Arc::new(NativeSkillRegistry::new());
//! let orchestrator = Orchestrator::new(llm_config, mcp, native_skills)?;
//!
//! let stream = orchestrator.chat("Hello, what time is it?").await?;
//! ```

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use backon::Retryable;
use futures::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::{FailoverConfig, FallbackModel, LlmConfig};
use crate::mcp::outcome::{McpToolFailure, ToolOutcome};
use crate::mcp::registry::McpRegistry;
use crate::normalized::{NormalizedEvent, RuntimeStepKind};
use crate::uar::rag::authority::{KnowledgeAuthority, KnowledgeBlocked, KnowledgeLease, KnowledgeLineage};
use crate::uar::runtime::native_skill::NativeSkillRegistry;
use crate::uar::runtime::tool_admission::{DispatchOutcomeUnknown, ToolExecutionKind};
use crate::uar::tools::descriptor::{
    ApprovalClass, Exposure, ToolCollision, ToolDescriptor, ToolEffect,
};
use crate::uar::tools::validate;

use super::{
    LlmDriver, LlmRequest, Message, MessageContent, MessageRole, ToolCall, ToolCallFunction,
    anthropic_cache::CacheStrategy,
};

/// Build the protocol driver for a resolved LLM configuration.
///
/// Anthropic models use the native Messages API when its runtime gate is on;
/// all other configurations retain liter-llm's compatible provider routing.
pub fn build_driver(llm_config: &LlmConfig) -> anyhow::Result<Arc<dyn LlmDriver>> {
    build_driver_inner(llm_config, &mut Default::default())
}

/// Capture actual construction inputs once, retaining them even on failure.
/// Empty-key constructor-owned credentials remain outside this finite corpus.
pub(crate) fn build_driver_captured(
    llm_config: &LlmConfig,
    capture: &mut crate::uar::runtime::turn::host::RunSecretScrubber,
) -> anyhow::Result<Arc<dyn LlmDriver>> {
    build_driver_inner(llm_config, capture)
        .map_err(|_| anyhow::anyhow!("Provider client construction failed"))
}

pub(crate) fn capture_client_config(
    config: &mut liter_llm::ClientConfig,
    capture: &mut crate::uar::runtime::turn::host::RunSecretScrubber,
) {
    use secrecy::ExposeSecret;
    let key = config.api_key.expose_secret();
    let mut values = vec![key.to_owned().into()];
    if let Some(url) = &config.base_url {
        values.push(url.clone().into());
    }
    capture.extend(crate::uar::runtime::turn::host::RunSecretScrubber::from_values(values));
    // Liter fills a missing key only. Do not disable that legacy path for an
    // empty key, and do not independently rediscover provider environment.
    if !key.is_empty() {
        config.load_env = false;
    }
}

fn build_driver_inner(
    llm_config: &LlmConfig,
    capture: &mut crate::uar::runtime::turn::host::RunSecretScrubber,
) -> anyhow::Result<Arc<dyn LlmDriver>> {
    anyhow::ensure!(
        !llm_config.model.trim().is_empty(),
        "No LLM model configured; select a provider model or set UAR_LLM__MODEL explicitly"
    );
    // ADR-010 §1a (b)+(c). Every inference path -- primary, failover, server,
    // turn bindings -- constructs its driver here, so this is the one place
    // that can make "local-only" a guarantee rather than a configuration
    // preference. Fails closed: no driver is returned, so no request is sent.
    if let Some(url) = &llm_config.base_url {
        capture.extend(
            crate::uar::runtime::turn::host::RunSecretScrubber::from_values(vec![
                url.clone().into(),
            ]),
        );
    }
    super::local_only::check_base_url(llm_config.base_url.as_deref())?;

    let (model_provider_id, model_id) = super::registry::split_model_string_pub(&llm_config.model);
    let provider_id = llm_config
        .host_provider_kind
        .as_deref()
        .or(llm_config.resolved_provider_id.as_deref())
        .unwrap_or(&model_provider_id);
    if provider_id == "anthropic" && super::anthropic_native_driver_enabled() {
        let api_key = llm_config
            .api_key
            .clone()
            .or_else(|| llm_config.provider_keys.get("anthropic").cloned())
            .unwrap_or_default();
        capture.extend(
            crate::uar::runtime::turn::host::RunSecretScrubber::from_values(vec![
                api_key.clone().into(),
            ]),
        );
        return Ok(Arc::new(super::anthropic_driver::AnthropicDriver::new(
            api_key,
            llm_config.resolved_model_id.clone().unwrap_or(model_id),
            llm_config.base_url.clone(),
            None,
            None,
            None,
        )));
    }

    let mut client_config = crate::config::build_client_config(llm_config);
    capture_client_config(&mut client_config, capture);
    tracing::info!(
        target: "llm",
        provider = %provider_id,
        model = %model_id,
        timeout_secs = llm_config.timeout_secs,
        max_retries = llm_config.max_retries,
        "Built LLM client with effective request timeout"
    );
    let driver = match (&llm_config.resolved_provider_id, &llm_config.resolved_model_id) {
        (Some(provider), Some(model)) => super::LiterLlmDriver::from_selected_route(
            client_config,
            llm_config.model.clone(),
            provider_id,
            format!("{provider}/{model}"),
            model.clone(),
            llm_config.parallel_tool_calls,
        )?,
        _ => super::LiterLlmDriver::new(
            client_config,
            llm_config.model.clone(),
            llm_config.parallel_tool_calls,
        )?,
    };
    Ok(Arc::new(driver))
}

type DriverEventStream = Pin<Box<dyn Stream<Item = anyhow::Result<NormalizedEvent>> + Send>>;

/// An admitted invocation whose executor body was never entered.
#[derive(Debug)]
struct ToolDispatchBlocked(&'static str);

impl std::fmt::Display for ToolDispatchBlocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ToolDispatchBlocked {}

fn tool_without_execution_receipt(error: &anyhow::Error) -> bool {
    error.is::<ToolDispatchBlocked>() || error.is::<DispatchOutcomeUnknown>() || error.is::<KnowledgeBlocked>()
        || error.is::<crate::uar::runtime::skills::activation::SkillActivationInvalidated>()
}

fn execution_error_code(error: &anyhow::Error) -> &'static str {
    if error.is::<KnowledgeBlocked>() {
        KnowledgeBlocked::CODE
    } else if error.is::<crate::uar::runtime::skills::activation::SkillActivationInvalidated>() {
        "skill_activation_invalidated"
    } else if error.is::<DispatchOutcomeUnknown>() {
        "TOOL_OUTCOME_UNKNOWN"
    } else if error.is::<ToolDispatchBlocked>() {
        "TOOL_DISPATCH_REFUSED"
    } else {
        "TERMINAL_RESULT_PERSISTENCE_FAILED"
    }
}

/// A failover destination whose own context window cannot hold the request
/// even after optional history is displaced. Raised before any provider call.
#[derive(Debug)]
struct FallbackBudgetRefusal {
    /// Stable reduction code, the same one the primary budget path emits.
    code: &'static str,
    message: String,
}

impl std::fmt::Display for FallbackBudgetRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for FallbackBudgetRefusal {}

/// Read-only run usage evidence. This is separate from billing reservations and
/// settlement: absent counters never erase an applicable per-call report.
#[derive(Clone, Default)]
pub(crate) struct ModelUsageObservation(Arc<std::sync::Mutex<Vec<Arc<ModelCallObservation>>>>, bool, Arc<tokio::sync::Mutex<()>>);

impl std::fmt::Debug for ModelUsageObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelUsageObservation").finish_non_exhaustive()
    }
}

type PreparedPacket = (LlmRequest, Option<crate::uar::prompt_cache::PrefixLookup>);

#[derive(Default)]
struct ModelCallObservation {
    skill_guard: std::sync::OnceLock<ProviderSkillGuard>,
    skill_wire_verified: std::sync::atomic::AtomicBool,
    manifest: std::sync::Mutex<Option<crate::uar::runtime::prompt::manifest::AttemptManifest>>,
    pending_prefix: std::sync::Mutex<Option<crate::uar::prompt_cache::PendingPrefixFill>>,
    receipt_submission: std::sync::atomic::AtomicU8,
    // 0 = unresolved opening, 1 = known local preparation, 2 = submitted.
    submission: std::sync::atomic::AtomicU8,
    usage: std::sync::Mutex<Option<(u32, u32, Option<u32>, Option<u32>, Option<u32>)>>,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct ModelUsageTotals {
    pub submitted_calls: usize,
    pub unresolved_calls: usize,
    pub input: Option<u32>,
    pub output: Option<u32>,
    pub cache_read: Option<u32>,
    pub cache_creation: Option<u32>,
    pub uncached_input: Option<u32>,
}

impl ModelCallObservation {
    fn submitted(&self) {
        self.submission.store(2, std::sync::atomic::Ordering::Release);
    }

    fn observe(&self, event: &NormalizedEvent) {
        if let NormalizedEvent::Usage {
            prompt_tokens, completion_tokens, cached_tokens, cache_creation_tokens, uncached_input_tokens, ..
        } = event {
            let mut usage = self.usage.lock().unwrap_or_else(|error| error.into_inner());
            let previous = *usage;
            let uncached = uncached_input_tokens.or_else(|| {
                prompt_tokens.checked_sub((*cached_tokens)?).and_then(|input| {
                    input.checked_sub((*cache_creation_tokens)?)
                })
            });
            *usage = Some((
                previous.map_or(*prompt_tokens, |old| old.0.max(*prompt_tokens)),
                previous.map_or(*completion_tokens, |old| old.1.max(*completion_tokens)),
                previous.and_then(|old| old.2).into_iter().chain(*cached_tokens).max(),
                previous.and_then(|old| old.3).into_iter().chain(*cache_creation_tokens).max(),
                previous.and_then(|old| old.4).into_iter().chain(uncached).max(),
            ));
        }
    }
}

impl ModelUsageObservation {
    fn begin_call(&self) -> Arc<ModelCallObservation> {
        let call = Arc::new(ModelCallObservation::default());
        self.0.lock().unwrap_or_else(|error| error.into_inner()).push(call.clone());
        call
    }

    pub(crate) fn managed() -> Self { Self(Default::default(), true, Default::default()) }

    pub(crate) async fn publication(&self) -> tokio::sync::MutexGuard<'_, ()> { self.2.lock().await }

    pub(crate) fn selected(&self, manifest: serde_json::Value, kind: &'static str) -> SelectedAttempt {
        let call = self.begin_call();
        call.submission.store(1, std::sync::atomic::Ordering::Release);
        call.receipt_submission.store(1, std::sync::atomic::Ordering::Release);
        *call.manifest.lock().unwrap_or_else(|error| error.into_inner()) =
            Some(crate::uar::runtime::prompt::manifest::AttemptManifest::new(manifest, kind));
        SelectedAttempt(call)
    }

    pub(crate) fn completed_receipts(&self, terminal: Option<&'static str>) -> Vec<serde_json::Value> {
        let calls = self.0.lock().unwrap_or_else(|error| error.into_inner());
        calls.iter().filter_map(|call| {
            let mut locked = call.manifest.lock().unwrap_or_else(|error| error.into_inner());
            let manifest = locked.as_mut()?;
            if manifest.published { return None; }
            if matches!(manifest.outcome, "preparing" | "opening" | "streaming") {
                let outcome = terminal?;
                manifest.outcome = if outcome == "failed" && manifest.outcome == "streaming" { "stream_failed" } else { outcome };
            }
            manifest.published = true;
            let submission = call.receipt_submission.load(std::sync::atomic::Ordering::Acquire);
            let mut receipt = manifest.snapshot(submission, *call.usage.lock().unwrap_or_else(|error| error.into_inner()));
            if let Some(guard) = call.skill_guard.get()
                && let Some(projection) = manifest.prepared.get("skill_reattachment").filter(|value| value.is_object())
            {
                // The peer's response and the adapter's check of its exact
                // submitted bytes are independent. Preparation alone proves neither.
                let skills = if submission == 2 && call.skill_wire_verified.load(std::sync::atomic::Ordering::Acquire) {
                    guard.rendered_observations(projection)
                } else { None };
                receipt["skill_prompt_observation"] = serde_json::json!({
                    "status": if skills.is_some() { "confirmed" } else if submission == 1 { "not_submitted" } else { "unconfirmed" },
                    "request_usage_ref": manifest.id,
                    "rendered_sha256": projection["rendered_sha256"],
                    "skills": skills.unwrap_or_default(),
                });
            }
            Some(receipt)
        }).collect()
    }

    pub(crate) fn mark_cancelled(&self) {
        let calls = self.0.lock().unwrap_or_else(|error| error.into_inner());
        for call in calls.iter() {
            let mut locked = call.manifest.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(manifest) = locked.as_mut() && matches!(manifest.outcome, "preparing" | "opening" | "streaming") {
                manifest.outcome = "cancelled";
            }
        }
    }

    /// The last completed answer carries its host-selected endpoint, independently of
    /// provider-reported model aliases, router decisions, and auxiliary receipts.
    pub(crate) fn completed_answer_endpoint(&self) -> Option<(String, String)> {
        let calls = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for call in calls.iter().rev() {
            let locked = call.manifest.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(manifest) = locked.as_ref() && manifest.outcome == "completed" && !manifest.is_auxiliary() {
                return Some((manifest.prepared["destination_model"].as_str()?.into(),
                    manifest.prepared["connection_fingerprint"].as_str()?.into()));
            }
        }
        None
    }

    pub(crate) fn serving_destinations(&self) -> (Option<String>, std::collections::BTreeSet<String>, bool) {
        let calls = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let mut completed = None;
        let mut submitted = std::collections::BTreeSet::new();
        let mut unknown = false;
        for call in calls.iter() {
            let locked = call.manifest.lock().unwrap_or_else(|error| error.into_inner());
            let Some(manifest) = locked.as_ref() else { continue };
            let Some(model) = manifest.prepared["destination_model"].as_str() else { continue };
            match call.receipt_submission.load(std::sync::atomic::Ordering::Acquire) {
                2 => { submitted.insert(model.to_owned()); }
                1 => {}
                _ => unknown = true,
            }
            if manifest.outcome == "completed" && !manifest.is_auxiliary() { completed = Some(model.to_owned()); }
        }
        (completed, submitted, unknown)
    }

    pub(crate) fn final_served_report(&self) -> Option<(Option<String>, String)> {
        let calls = self.0.lock().unwrap_or_else(|error| error.into_inner());
        for call in calls.iter().rev() {
            let locked = call.manifest.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(manifest) = locked.as_ref() && manifest.outcome == "completed" && !manifest.is_auxiliary() {
                let report = manifest.prepared.get("served_model")?;
                return Some((report["provider"].as_str().map(str::to_owned), report["model"].as_str()?.to_owned()));
            }
        }
        None
    }

    pub(crate) fn totals(&self) -> ModelUsageTotals {
        let calls = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let mut submitted_calls = 0;
        let mut unresolved_calls = 0;
        let reports = calls.iter().filter_map(|call| {
            if call.manifest.lock().unwrap_or_else(|error| error.into_inner()).as_ref().is_some_and(|manifest|
                manifest.is_auxiliary() && manifest.prepared["attempt_kind"] != "graph_router") { return None; }
            match call.submission.load(std::sync::atomic::Ordering::Acquire) {
                1 => None,
                2 => {
                    submitted_calls += 1;
                    Some(*call.usage.lock().unwrap_or_else(|error| error.into_inner()))
                }
                _ => {
                    // An uninstrumented failure/cancelled opening cannot certify
                    // no send. Keep availability unknown without counting arrival.
                    unresolved_calls += 1;
                    Some(None)
                }
            }
        }).collect::<Vec<_>>();
        if reports.is_empty() {
            return ModelUsageTotals::default();
        }
        ModelUsageTotals {
            submitted_calls,
            unresolved_calls,
            input: reports.iter().try_fold(0u32, |total, report| total.checked_add(report.as_ref()?.0)),
            output: reports.iter().try_fold(0u32, |total, report| total.checked_add(report.as_ref()?.1)),
            cache_read: reports.iter().try_fold(0u32, |total, report| total.checked_add(report.as_ref()?.2?)),
            cache_creation: reports.iter().try_fold(0u32, |total, report| total.checked_add(report.as_ref()?.3?)),
            uncached_input: reports.iter().try_fold(0u32, |total, report| total.checked_add(report.as_ref()?.4?)),
        }
    }
}

#[derive(Clone)]
pub(crate) struct SelectedAttempt(Arc<ModelCallObservation>);

impl SelectedAttempt {
    fn update(&self, apply: impl FnOnce(&mut crate::uar::runtime::prompt::manifest::AttemptManifest)) {
        if let Some(manifest) = self.0.manifest.lock().unwrap_or_else(|error| error.into_inner()).as_mut()
            && !manifest.published { apply(manifest); }
    }

    fn bind_prefix(&self, lookup: Option<crate::uar::prompt_cache::PrefixLookup>, request: &LlmRequest) {
        let Some(mut lookup) = lookup else { return };
        let Some(rendered) = request.messages.first().filter(|message| message["role"] == "system")
            .and_then(|message| message["content"].as_str()) else { return };
        let pending = lookup.bind_rendered(rendered);
        *self.0.pending_prefix.lock().unwrap_or_else(|error| error.into_inner()) = pending;
        lookup.receipt["lookup"] = lookup.receipt["decision"].clone();
        if matches!(lookup.receipt["decision"].as_str(), Some("hit" | "miss")) {
            lookup.receipt["decision"] = "prepared_only".into();
        }
        self.update(|manifest| manifest.cache = Some(lookup.receipt));
    }

    async fn store_admitted_prefix(&self) {
        self.update(|manifest| {
            if let Some(cache) = &mut manifest.cache && cache["decision"] == "prepared_only" {
                cache["decision"] = cache["lookup"].clone();
            }
        });
        let pending = self.0.pending_prefix.lock().unwrap_or_else(|error| error.into_inner()).take();
        if let Some(fill) = pending {
            let result = fill.store().await;
            self.update(|manifest| {
                if result == KnowledgeBlocked::CODE { manifest.cache = None; }
                else if let Some(cache) = &mut manifest.cache { cache["storage"] = result.into(); }
            });
        }
    }

    pub(crate) fn refused(&self) { self.update(|manifest| manifest.outcome = "local_refusal"); }

    pub(crate) fn prepared(&self, current: serde_json::Value) {
        self.update(|manifest| {
            if let (Some(base), Some(current)) = (manifest.prepared.as_object_mut(), current.as_object()) {
                base.extend(current.clone());
            }
        });
    }

    pub(crate) fn reported_model(&self, provider: Option<&str>, model: &str) {
        let label = |value: &str| !value.is_empty() && value.len() <= 256 &&
            value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b':'));
        if label(model) {
            self.update(|manifest| manifest.prepared["served_model"] = serde_json::json!({
                "model":model,"provider":provider.filter(|provider| label(provider))}));
        }
    }

    pub(crate) async fn track(&self, future: impl std::future::Future<Output=anyhow::Result<DriverEventStream>>) -> anyhow::Result<DriverEventStream> {
        let opened = MODEL_CALL_OBSERVATION.scope(self.0.clone(), future).await;
        let mut stream = match opened {
            Ok(stream) => stream,
            Err(error) => {
                use crate::uar::runtime::cost_budget::BudgetFailureOrigin;
                let cause = error.downcast_ref::<BudgetFailureOrigin>();
                if matches!(cause, Some(BudgetFailureOrigin::Admission | BudgetFailureOrigin::ModeledUnavailable | BudgetFailureOrigin::ModeledExceeded { .. })) {
                    let _ = self.0.receipt_submission.compare_exchange(0, 1, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire);
                    let _ = self.0.submission.compare_exchange(0, 1, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire);
                }
                self.update(|manifest| {
                    manifest.outcome = match cause {
                        Some(BudgetFailureOrigin::RootCancellation) => "cancelled",
                        Some(BudgetFailureOrigin::RootDeadline) => "deadline_exceeded",
                        _ if self.0.receipt_submission.load(std::sync::atomic::Ordering::Acquire) == 1 => "local_refusal",
                        _ => "opening_failed",
                    };
                    if error.downcast_ref::<KnowledgeBlocked>().is_some() {
                        manifest.cache = None;
                    }
                    manifest.prepared["failure_code"] = serde_json::json!(Orchestrator::skill_failure(&error).map(|(code, _)| code)
                        .or_else(|| super::ProviderError::from_anyhow(&error).map(super::ProviderError::code))
                        .or_else(|| crate::uar::runtime::cost_budget::client_failure(&error).map(|(code, _)| code)).unwrap_or("attempt_failed"));
                });
                return Err(error);
            }
        };
        self.0.submitted();
        self.update(|manifest| manifest.outcome = "streaming");
        let attempt = self.clone();
        Ok(Box::pin(async_stream::stream! {
            let mut done = false;
            while let Some(event) = MODEL_CALL_OBSERVATION.scope(attempt.0.clone(), stream.next()).await {
                if let Ok(event) = &event {
                    attempt.0.observe(event);
                    if attempt.0.receipt_submission.load(std::sync::atomic::Ordering::Acquire) == 2 &&
                        matches!(event, NormalizedEvent::MessageDelta { .. } | NormalizedEvent::ToolCallComplete { .. } | NormalizedEvent::Done) {
                        attempt.store_admitted_prefix().await;
                    }
                }
                match &event {
                    Ok(NormalizedEvent::Done) => {
                        done = true;
                        attempt.update(|manifest| { if manifest.outcome == "streaming" { manifest.outcome = "completed"; } });
                    }
                    Err(error) => attempt.update(|manifest| {
                        use crate::uar::runtime::cost_budget::BudgetFailureOrigin;
                        manifest.outcome = match error.downcast_ref::<BudgetFailureOrigin>() {
                            Some(BudgetFailureOrigin::RootCancellation) => "cancelled",
                            Some(BudgetFailureOrigin::RootDeadline) => "deadline_exceeded",
                            _ => "stream_failed",
                        };
                    }),
                    Ok(NormalizedEvent::Error { .. }) => attempt.update(|manifest| manifest.outcome = "stream_failed"),
                    _ => {}
                }
                yield event;
            }
            if !done { attempt.update(|manifest| { if manifest.outcome == "streaming" { manifest.outcome = "incomplete"; } }); }
        }))
    }
}

pub(crate) fn record_attempt_opening() {
    let _ = MODEL_CALL_OBSERVATION.try_with(|call| {
        call.submission.store(0, std::sync::atomic::Ordering::Release);
        call.receipt_submission.store(0, std::sync::atomic::Ordering::Release);
        SelectedAttempt(call.clone()).update(|manifest| manifest.outcome = "opening");
    });
}

pub(crate) fn current_attempt() -> Option<SelectedAttempt> {
    MODEL_CALL_OBSERVATION.try_with(|call| SelectedAttempt(Arc::clone(call))).ok()
}

struct ProviderSkillGuard {
    context: std::sync::Weak<tokio::sync::Mutex<crate::uar::runtime::skills::activation::ActivationContext>>,
    pins: Vec<crate::uar::persistence::checkpoint_resume::CheckpointSkillActivation>,
}

impl ProviderSkillGuard {
    fn rendered_observations(&self, projection: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
        let fragments = projection["fragments"].as_array()?;
        if fragments.len() != self.pins.len() { return None; }
        let mut rendered = std::collections::BTreeMap::new();
        for fragment in fragments {
            let id = fragment["skill_id"].as_str()?;
            let digest = fragment["retained_rendered_sha256"].as_str()?;
            if rendered.insert(id, digest).is_some() { return None; }
        }
        self.pins.iter().map(|pin| {
            let digest = rendered.remove(pin.skill_id.as_str())?;
            Some(serde_json::json!({
                "skill_id":pin.skill_id, "scope":pin.scope, "source":pin.source,
                "version":pin.version, "body_digest":pin.body_digest, "rendered_digest":digest,
            }))
        }).collect()
    }
}

pub(crate) async fn bind_provider_skills(
    context: &Arc<tokio::sync::Mutex<crate::uar::runtime::skills::activation::ActivationContext>>,
    fragments: Option<&[crate::uar::runtime::prompt::PromptFragment]>,
) -> anyhow::Result<()> {
    let current = context.lock().await;
    if let Some(fragments) = fragments {
        current.revalidate_projection(fragments).await?;
    } else {
        current.revalidate().await?;
    }
    let pins: Vec<_> = current.active().iter().map(|entry| entry.identity()).collect();
    if !pins.is_empty() && let Some(attempt) = current_attempt() {
        attempt.0.skill_guard.set(ProviderSkillGuard { context: Arc::downgrade(context), pins })
            .map_err(|_| crate::uar::runtime::skills::activation::SkillActivationInvalidated)?;
    }
    Ok(())
}

/// Called after durable accounting and again by each HTTP leaf after encoding.
pub(crate) async fn revalidate_provider_skills() -> anyhow::Result<()> {
    let Some(attempt) = current_attempt() else { return Ok(()); };
    let Some(guard) = attempt.0.skill_guard.get() else { return Ok(()); };
    let context = guard.context.upgrade().ok_or(crate::uar::runtime::skills::activation::SkillActivationInvalidated)?;
    let current = context.lock().await;
    anyhow::ensure!(current.active().iter().map(|entry| entry.identity()).eq(guard.pins.iter().cloned()),
        crate::uar::runtime::skills::activation::SkillActivationInvalidated);
    current.revalidate().await
}

/// Read only the trusted attempt's prepared slot. Tool arguments, conversation
/// messages and provider payloads cannot declare a skill projection.
pub(crate) fn prepared_skill_wire_slot() -> Option<(usize, String)> {
    MODEL_CALL_OBSERVATION.try_with(|call| {
        let locked = call.manifest.lock().unwrap_or_else(|error| error.into_inner());
        let receipt = locked.as_ref()?.prepared.get("skill_reattachment")?;
        Some((usize::try_from(receipt["message_index"].as_u64()?).ok()?, receipt["rendered_sha256"].as_str()?.to_owned()))
    }).ok().flatten()
}

/// The concrete adapter verified the required skill slot in the bytes it
/// hands to its transport. A confirmed response is recorded separately.
pub(crate) fn record_verified_skill_wire() {
    let _ = MODEL_CALL_OBSERVATION.try_with(|call| call.skill_wire_verified.store(true, std::sync::atomic::Ordering::Release));
}

pub(crate) fn skill_refused_before_submission(error: &anyhow::Error) -> bool {
    Orchestrator::skill_failure(error).is_some() &&
        MODEL_CALL_OBSERVATION.try_with(|call| call.submission.load(std::sync::atomic::Ordering::Acquire) == 1).unwrap_or(false)
}

pub(crate) fn record_attempt_wire(receipt: &serde_json::Value) {
    let _ = MODEL_CALL_OBSERVATION.try_with(|call| {
        SelectedAttempt(call.clone()).update(|manifest| manifest.wire = Some(receipt.clone()));
    });
}

/// Host-owned input dependencies and, when present, the exact vetted retrieval fragment.
#[derive(Clone)]
pub(crate) struct ProviderKnowledge {
    authority: KnowledgeAuthority,
    lineage: KnowledgeLineage,
    retrieval: Option<Arc<(crate::uar::runtime::prompt::PromptFragment, KnowledgeLineage)>>,
    open_timeout: std::time::Duration,
}

impl ProviderKnowledge {
    pub(crate) fn new(authority: KnowledgeAuthority, lineage: KnowledgeLineage) -> Self {
        let policy = crate::uar::settings::resilience_policy::ResiliencePolicy::default();
        Self { authority, lineage, retrieval: None, open_timeout: std::time::Duration::from_millis(policy.stream_start_timeout_ms) }
    }

    pub(crate) fn with_open_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.open_timeout = timeout;
        self
    }

    pub(crate) fn with_retrieval(mut self, fragment: crate::uar::runtime::prompt::PromptFragment, lineage: KnowledgeLineage) -> Self {
        self.lineage.merge(&lineage);
        self.retrieval = Some(Arc::new((fragment, lineage)));
        self
    }

    pub(crate) fn cache_source(&self, fragment: &crate::uar::runtime::prompt::PromptFragment) -> Option<(&KnowledgeAuthority, &KnowledgeLineage)> {
        let (vetted, pins) = self.retrieval.as_deref()?;
        (fragment == vetted && !pins.is_empty() && pins == &self.lineage).then_some((&self.authority, pins))
    }

    pub(crate) async fn open<T>(knowledge: Option<&Self>, opening: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        let Some(knowledge) = knowledge.filter(|binding| !binding.lineage.is_empty()) else { return opening.await };
        if let Err(blocked) = knowledge.authority.check(&knowledge.lineage).await {
            record_provider_preparation();
            return Err(blocked.into());
        }
        PROVIDER_KNOWLEDGE.scope(knowledge.clone(), opening).await
    }
}

/// Hold the release fence through opening a transport, never through its returned event stream.
pub(crate) async fn provider_knowledge_lease() -> Result<Option<(KnowledgeLease, std::time::Duration)>, KnowledgeBlocked> {
    let Ok(knowledge) = PROVIDER_KNOWLEDGE.try_with(Clone::clone) else { return Ok(None) };
    let lease = knowledge.authority.lease(&knowledge.lineage).await?;
    if let Some(attempt) = current_attempt() {
        attempt.prepared(serde_json::json!({
            "knowledge_lineage_sha256": crate::uar::runtime::checkpoint::raw_digest(&knowledge.lineage),
        }));
    }
    Ok(Some((lease, knowledge.open_timeout)))
}

pub(crate) async fn submit_provider_open<T>(opening: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    let lease = provider_knowledge_lease().await?;
    record_provider_submission();
    if let Some((_lease, timeout)) = lease {
        Ok(tokio::time::timeout(timeout, opening).await.map_err(|_| super::ProviderError::timeout("Provider opening timed out"))?)
    } else {
        Ok(opening.await)
    }
}

tokio::task_local! {
    static PROVIDER_KNOWLEDGE: ProviderKnowledge;
    static MODEL_CALL_OBSERVATION: Arc<ModelCallObservation>;
}

/// Native adapters establish that no transport has yet been submitted. A
/// cancellation or refusal in this local section cannot manufacture a call.
pub(crate) fn record_provider_preparation() {
    crate::uar::runtime::cost_budget::observe_modeled_submission(false);
    let _ = MODEL_CALL_OBSERVATION.try_with(|call| {
        for state in [&call.submission, &call.receipt_submission] {
            let _ = state.compare_exchange(0, 1, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire);
        }
    });
}

/// Begin the conservative cost liability at the adapter handoff. A fallible
/// transport may still be preparing headers or connecting at this point.
pub(crate) fn record_provider_submission() {
    crate::uar::runtime::cost_budget::observe_modeled_submission(true);
    let _ = MODEL_CALL_OBSERVATION.try_with(|call| {
        call.submitted();
        call.receipt_submission.store(0, std::sync::atomic::Ordering::Release);
    });
}

pub(crate) fn record_confirmed_provider_response() {
    let _ = MODEL_CALL_OBSERVATION.try_with(|call| call.receipt_submission.store(2, std::sync::atomic::Ordering::Release));
}

async fn open_driver_stream(
    driver: &dyn LlmDriver,
    request: LlmRequest,
    start_timeout: std::time::Duration,
    idle_timeout: std::time::Duration,
    memory_submission: Option<NormalizedEvent>,
    observation: &ModelUsageObservation,
) -> anyhow::Result<DriverEventStream> {
    let call = MODEL_CALL_OBSERVATION.try_with(Arc::clone).unwrap_or_else(|_| observation.begin_call());
    call.submission.store(0, std::sync::atomic::Ordering::Release);
    call.receipt_submission.store(0, std::sync::atomic::Ordering::Release);
    SelectedAttempt(call.clone()).update(|manifest| manifest.outcome = "opening");
    let opened = tokio::time::timeout(
        start_timeout,
        MODEL_CALL_OBSERVATION.scope(call.clone(), driver.stream(request)),
    ).await;
    let mut stream = match opened {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            let local_refusal = matches!(
                error.downcast_ref::<crate::uar::runtime::cost_budget::BudgetFailureOrigin>(),
                Some(crate::uar::runtime::cost_budget::BudgetFailureOrigin::Admission
                    | crate::uar::runtime::cost_budget::BudgetFailureOrigin::ModeledUnavailable
                    | crate::uar::runtime::cost_budget::BudgetFailureOrigin::ModeledExceeded { .. })
            );
            if local_refusal {
                // A leaf hook wins over classification: HTTP rejection after
                // transport submission is still an applicable call.
                let _ = call.submission.compare_exchange(
                    0, 1, std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                );
            }
            return Err(error);
        }
        Err(_) => return Err(super::ProviderError::timeout(format!(
            "LLM stream start timed out after {} ms", start_timeout.as_millis()
        )).into()),
    };

    // Preserve aggregate driver-call accounting; the receipt tracks the
    // separate adapter-confirmed transport cut.
    call.submitted();
    let prelude_call = Arc::clone(&call);
    let mut stream = Box::pin(async_stream::stream! {
        while let Some(event) = MODEL_CALL_OBSERVATION.scope(call.clone(), stream.next()).await {
            if let Ok(event) = &event {
                call.observe(event);
            }
            yield event;
        }
    });

    // Provider lifecycle/usage metadata is not committed assistant output.
    // Keep this prelude inside the retry boundary; otherwise Anthropic's
    // message_start makes a subsequent content-free stall non-retryable.
    // Coalesce the two metadata kinds so an untrusted prelude cannot grow
    // without bound. Metadata does not reset the first-output deadline.
    let mut prelude = Vec::new();
    let first = tokio::time::timeout(idle_timeout, async {
        loop {
            let Some(event) = stream.next().await else {
                return Err::<NormalizedEvent, anyhow::Error>(super::ProviderError::new(None, super::ProviderErrorKind::Stream, None, "Provider stream closed before semantic output").into());
            };
            let event = event?;
            match &event {
                NormalizedEvent::StreamStart { .. } | NormalizedEvent::Usage { .. } => {
                    prelude.retain(|previous| {
                        std::mem::discriminant(previous) != std::mem::discriminant(&event)
                    });
                    prelude.push(event);
                }
                NormalizedEvent::Custom { source, event_name, payload } if
                    prelude_call.manifest.lock().unwrap_or_else(|error| error.into_inner()).as_ref().is_some_and(|manifest|
                        (source == "uar.request" && event_name == "budget_receipt" && manifest.wire.as_ref() == Some(payload))
                        || (super::liter_driver::is_served_model_event(source, event_name) && manifest.prepared.get("served_model") == Some(payload))) => {
                    prelude.retain(|previous| !matches!(previous, NormalizedEvent::Custom { source: prior_source, event_name: prior_event, .. }
                        if prior_source == source && prior_event == event_name));
                    prelude.push(event);
                }
                NormalizedEvent::MessageDelta { text }
                | NormalizedEvent::ThinkingDelta { text }
                | NormalizedEvent::ReasoningDelta { text }
                    if text.is_empty() => {}
                NormalizedEvent::Error { message, code } => {
                    use super::ProviderErrorKind as Kind;
                    let kind = match code.as_deref() {
                        Some("rate_limit_error" | "provider_rate_limited") => Kind::RateLimited,
                        Some("overloaded_error" | "api_error" | "provider_overloaded") => Kind::Overloaded,
                        Some("provider_timeout") => Kind::Timeout,
                        Some("provider_transport_failed") => Kind::Transport,
                        Some("provider_stream_failed") => Kind::Stream,
                        Some("authentication_error" | "permission_error" | "provider_authentication_failed") => Kind::Authentication,
                        Some("invalid_request_error" | "provider_invalid_request") => Kind::InvalidRequest,
                        _ => Kind::External,
                    };
                    return Err(super::ProviderError::new(None, kind, None, message.clone()).into());
                }
                _ => return Ok(event),
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| {
        super::ProviderError::timeout(format!(
            "LLM stream idle timed out after {} ms before semantic output",
            idle_timeout.as_millis()
        ))
    })??;
    prelude.push(first);
    let stream =
        futures::stream::iter(prelude.into_iter().map(Ok::<_, anyhow::Error>)).chain(stream);
    Ok(Box::pin(async_stream::stream! {
        let mut memory_submission = memory_submission;
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            let event = match event {
                Ok(event) => event,
                Err(error) => { yield Err(error); break; }
            };
            if matches!(&event, NormalizedEvent::Error { .. }) {
                memory_submission = None;
            }
            let response_observed = match &event {
                NormalizedEvent::MessageDelta { text }
                | NormalizedEvent::ThinkingDelta { text }
                | NormalizedEvent::ReasoningDelta { text } => !text.is_empty(),
                NormalizedEvent::ToolCallDelta { .. }
                | NormalizedEvent::ToolCallComplete { .. }
                | NormalizedEvent::Done => true,
                _ => false,
            };
            if response_observed && let Some(receipt) = memory_submission.take() {
                yield Ok(receipt);
            }
            yield Ok(event);
        }
    }))
}

fn prepend_attempt_manifest(
    stream: DriverEventStream,
    manifest: serde_json::Value,
) -> DriverEventStream {
    Box::pin(
        futures::stream::once(async move {
            Ok(NormalizedEvent::Custom {
                source: "uar.request".to_string(),
                event_name: "attempt_manifest".to_string(),
                payload: manifest,
            })
        })
        .chain(stream),
    )
}

/// Result of a tool approval gate check.
#[derive(Debug, Clone)]
pub enum ToolApprovalResult {
    /// Tool is approved, but may have required user confirmation. Execute serially.
    Approved,
    /// Host policy permits execution without user confirmation.
    Allowed,
    /// Governance was intentionally bypassed for a verified local-only process.
    GovernanceBypassed,
    /// Tool execution was rejected by the user or timed out.
    Rejected { reason: String },
    /// The run/root was cancelled while this exact invocation was unclaimed.
    Cancelled { reason: String },
}

/// A callback invoked before each tool call execution to allow approval/rejection.
/// Returns an admitted outcome to proceed or `Rejected` to skip the tool call.
pub type ToolApprovalGate = Arc<
    dyn Fn(
            crate::uar::runtime::tool_admission::ToolApprovalRequest,
        ) -> Pin<Box<dyn Future<Output = ToolApprovalResult> + Send>>
        + Send
        + Sync,
>;

/// Maximum number of tool loop iterations to prevent infinite loops.
const MAX_TOOL_ITERATIONS: usize = 10;

/// Accumulated state for a streaming tool call.
#[derive(Debug, Default, Clone)]
struct ToolCallAccumulator {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// Host execution authority used when selecting a model and offering tools to it.
#[derive(Clone, Default)]
pub(crate) struct ToolOfferPolicy {
    pub(crate) agent_id: String,
    pub(crate) approval: crate::uar::domain::policy::ToolApprovalPolicy,
    pub(crate) engine: Option<Arc<crate::uar::governance::engine::GovernanceEngine>>,
    pub(crate) gate: Option<crate::uar::governance::runtime_control::GovernanceGateHandle>,
    pub(crate) child_run: bool,
}

impl ToolOfferPolicy {
    pub(crate) async fn allows(&self, name: &str, approval_class: ApprovalClass) -> bool {
        use crate::uar::domain::policy::ToolApprovalPolicy;

        if self.approval == ToolApprovalPolicy::Deny {
            return false;
        }
        // Match the existing automatic local-root exception at invocation.
        if !self.child_run
            && self.approval == ToolApprovalPolicy::Auto
            && approval_class == ApprovalClass::NotRequired
            && self
                .gate
                .as_ref()
                .is_some_and(|gate| !gate.effective_enabled())
        {
            return true;
        }
        match &self.engine {
            Some(engine) => engine.is_tool_allowed(&self.agent_id, name).await,
            None => true,
        }
    }

    pub(crate) async fn allows_search(&self) -> bool {
        self.allows(
            crate::uar::runtime::native_skills::search_tools::SEARCH_TOOLS_NAME,
            ApprovalClass::NotRequired,
        )
        .await
    }

    pub(crate) async fn filter(
        &self,
        tools: BTreeMap<String, Arc<ToolDescriptor>>,
    ) -> BTreeMap<String, Arc<ToolDescriptor>> {
        let mut offered = BTreeMap::new();
        for (name, tool) in tools {
            if self.allows(&name, tool.approval_class).await {
                offered.insert(name, tool);
            }
        }
        offered
    }
}

/// LLM orchestrator with tool loop execution.
///
/// The orchestrator wraps an [`LlmDriver`] and adds:
/// - Tool call detection and accumulation
/// - Tool execution via MCP
/// - Automatic tool result feeding
/// - Request ID tracking
#[derive(Clone)]
pub struct Orchestrator {
    llm_config: LlmConfig,
    /// The captured route used for preparation and admission. The config model
    /// remains the bound driver's wire alias.
    primary_destination: String,
    mcp: Arc<McpRegistry>,
    driver: Arc<dyn LlmDriver>,
    model_usage: ModelUsageObservation,
    tool_identity_rejected: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Ordered fallback drivers activated when the primary driver errors.
    fallback_drivers: Vec<FailoverTarget>,
    /// Controls when/how to switch to the fallback driver.
    failover_config: FailoverConfig,
    /// Shared provider-health monitor (CH-03). When set, every driver
    /// success/failure updates `ProviderRegistry::health()` so subsequent
    /// routing decisions see the outcome immediately.
    health_monitor: Option<Arc<super::health::ProviderHealthMonitor>>,
    native_skills: Arc<NativeSkillRegistry>,
    /// Optional gate that is consulted before each tool call execution.
    /// If `None`, all tool calls are approved automatically.
    tool_approval_gate: Option<ToolApprovalGate>,
    tool_offer_policy: ToolOfferPolicy,
    /// Exact prepared-invocation authority used by standalone and paired hosts.
    tool_admission: Arc<crate::uar::runtime::tool_admission::ToolAdmissionRuntime>,
    #[cfg(feature = "bauar-native-admission-gate")]
    native_admission_gate:
        Arc<crate::uar::runtime::native_skills::search_tools_gate::NativeAdmissionGateObserver>,
    /// Optional sandbox runner for isolated code execution.
    sandbox_runner: Option<Arc<dyn crate::sandbox::SandboxRunner>>,
    sandbox_scope: Option<crate::sandbox::execution::SandboxRun>,
    terminal_scope: Option<crate::uar::tools::terminal_process::TerminalRun>,
    artifact_collector: Option<crate::uar::runtime::thread::artifacts::RunArtifactCollector>,
    thread_policy: Option<Arc<crate::uar::runtime::thread::policy_intersection::ThreadPolicy>>,
    /// Controls which tool calls are routed to the sandbox runner.
    tool_execution_mode: crate::uar::domain::artifact::ToolExecutionMode,
    resilience_policy: crate::uar::settings::resilience_policy::ResiliencePolicy,
    /// Bound applied once to every tool result when it is recorded into the
    /// model-visible history (MCP, native, and terminal results alike).
    tool_output_policy: crate::uar::runtime::context::truncate::TruncationPolicy,
    /// Per-run cache strategy copied into every policy-bearing tool-loop request.
    cache_strategy: Option<CacheStrategy>,
    prefix_cache: Option<crate::uar::prompt_cache::PreparedPrefixCache>,
    provider_knowledge: Option<ProviderKnowledge>,
    defer_knowledge_answer: bool,
    /// Host-resolved final-wire budget contract copied into every request.
    request_budget_contract: Option<crate::uar::runtime::context::budget::RequestBudgetContract>,
    /// Exact model/template/settings contracts used to rebuild every provider
    /// attempt from canonical history.
    destination_preparations: Option<Arc<DestinationRequestPreparations>>,
    /// Immutable host-captured authority and live admission evaluator for
    /// every public provider send in this run.
    destination_admission: Option<Arc<super::router::DestinationAdmission>>,
    /// The trusted host has a finite accounting envelope that requires a
    /// proven image bound before any provider stream can open.
    finite_accounting_requires_proven_image_bound: bool,
    /// Known context window of each failover destination, keyed by qualified
    /// model. A destination absent here is dispatched without a budget check.
    fallback_context_windows: BTreeMap<String, usize>,
    /// Settings-only exact profiles captured on the leaf clients for this run.
    endpoint_settings_profiles: BTreeMap<String, super::EndpointRequestProfile>,
    /// Unrendered, unreduced messages captured by the trusted host. Completed
    /// tool records are appended to this stream, never to a prepared view only.
    canonical_history: Option<Vec<Message>>,
    canonical_fragments: Option<Vec<crate::uar::runtime::prompt::PromptFragment>>,
    protected_continuity: Option<ProtectedContinuity>,
    skill_activation: Option<SkillActivationRuntime>,
    resolved_turn: Option<Arc<crate::uar::runtime::turn::ResolvedTurn>>,
    mcp_preflight: Option<Arc<crate::mcp::preflight::McpPreflight>>,
    shadow_turn: Option<(Arc<crate::uar::runtime::turn::ResolvedTurn>, Vec<Message>)>,
    world_state: Option<Arc<crate::uar::runtime::world_state::runtime::WorldStateRuntime>>,
    canonical_receipt_store: Option<Arc<dyn crate::uar::persistence::PersistenceLayer>>,
    secret_scrubber: crate::uar::runtime::turn::host::RunSecretScrubber,
    team_model_handoff: Option<crate::uar::runtime::turn::CollaborationRunBinding>,
    client_graph_state: Option<serde_json::Value>,
    client_tool_budget: Option<Arc<crate::uar::runtime::cost_budget::ModelCallBudget>>,
    run_model_bindings: Option<Arc<crate::uar::runtime::turn::bindings::RunModelBindings>>,
    governed_history: Option<crate::uar::runtime::context::reduce::GovernedHistory>,
    memory_context_observation: Option<MemoryContextObservation>,
}

#[derive(Clone)]
struct MemoryContextObservation {
    provenance: crate::uar::memory::context_builder::MemoryContextProvenance,
    marked_fragment: String,
}

fn prepared_system_contains(request: &LlmRequest, marked: &str) -> bool {
    let marked_text_part = |part: &serde_json::Value| {
        part["type"] == "text" && part["text"].as_str().is_some_and(|text| text.contains(marked))
    };
    let retained = request.messages.iter().any(|message| message["role"] == "system"
        && match &message["content"] {
            serde_json::Value::String(text) => text.contains(marked),
            serde_json::Value::Array(parts) => parts.iter().any(marked_text_part),
            _ => false,
        });
    // Native Anthropic overrides message-derived system content when these blocks exist.
    !marked.is_empty() && retained && request.anthropic_system.as_ref()
        .is_none_or(|blocks| blocks.iter().any(marked_text_part))
}

#[derive(Clone)]
struct SkillActivationRuntime {
    context: Arc<tokio::sync::Mutex<crate::uar::runtime::skills::activation::ActivationContext>>,
    strategy: crate::uar::context::ContextStrategy,
    model: String,
    context_limit: usize,
    summary: Option<(Arc<dyn LlmDriver>, crate::uar::runtime::context::budget::AuxiliaryRequestAllowance)>,
    budget: crate::config::SkillReattachmentBudget,
}

#[derive(Clone)]
struct FailoverTarget {
    model: String,
    provider_id: String,
    driver: Arc<dyn LlmDriver>,
}

/// Opaque provider state that must survive only through an explicitly
/// compatible destination. The body remains in canonical host storage; this
/// identity prevents transparent failover from rewriting or inventing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedContinuity {
    pub provider_id: String,
    pub endpoint_kind: String,
    pub protocol_revision: String,
}

pub(crate) fn destination_attempt_manifest(preparations: Option<&DestinationRequestPreparations>, model: &str,
    request: &LlmRequest) -> serde_json::Value {
    let profile = preparations.and_then(|profiles| profiles.profiles.get(model));
    let budget = request.budget_contract.as_ref().filter(|contract| contract.destination_model == model)
        .or_else(|| profile.map(|profile| &profile.budget_contract).filter(|contract| contract.destination_model == model));
    serde_json::json!({
        "schema_version":"uar.attempt-manifest.v1", "destination_model":model,
        "profile":profile.map(|profile| serde_json::json!({"id":profile.request_profile.profile_id,
            "revision":profile.request_profile.profile_revision,"endpoint_kind":profile.request_profile.endpoint_kind,
            "endpoint_fingerprint":profile.request_profile.endpoint_fingerprint,"model_revision":profile.request_profile.model_revision})),
        "wire_model_alias":profile.map(|profile| &profile.request_profile.wire_model),
        "template":profile.map(|profile| serde_json::json!({"id":profile.template.id,"revision":profile.template.revision,"wire_contract_id":profile.template.wire_contract_id,"sha256":crate::uar::runtime::checkpoint::raw_digest(&profile.template)})),
        "settings_revision":profile.map(|profile| &profile.request_profile.settings_revision),
        "request_profile_revision":profile.map(|profile| &profile.request_profile.profile_revision),
        "budgeting":{"label":if budget.is_some() {"budgeted"} else {"legacy_unbudgeted"}, "contract_present":budget.is_some(),
            "fit_guarantee":false,"reserved_output_tokens":budget.map(|contract| contract.limits.output_tokens),
            "reserved_reasoning_tokens":budget.map(|contract| contract.limits.additional_reasoning_tokens),
            "count_uncertainty_tokens":budget.map(|contract| contract.limits.count_uncertainty_tokens)},
        "warning": if budget.is_none() {Some("Provider dispatch is using the legacy unbudgeted path")} else {None}
    })
}

pub(crate) fn skill_render_options(model: &str, preparations: Option<&DestinationRequestPreparations>) -> crate::uar::runtime::prompt::RenderOptions {
    if let Some(profile) = preparations.and_then(|profiles| profiles.profiles.get(model)) {
        return profile.template.render_options();
    }
    let dialect = super::prompt_dialect::PromptDialect::detect(model);
    crate::uar::runtime::prompt::RenderOptions {
        prefers_xml_envelope: dialect.prefers_xml_envelope(), markdown_averse: dialect.markdown_averse(),
    }
}

/// Exact host-reviewed preparation contract for one destination model.
#[derive(Debug, Clone)]
pub struct DestinationRequestPreparation {
    pub destination: super::prompt_dialect::TemplateDestination,
    pub template: crate::uar::runtime::prompt::PromptTemplateProfile,
    pub request_profile: super::EndpointRequestProfile,
    pub budget_contract: crate::uar::runtime::context::budget::RequestBudgetContract,
    pub exact_settings: Option<serde_json::Value>,
    pub compatible_continuity: Vec<ProtectedContinuity>,
}

impl DestinationRequestPreparation {
    fn qualified_model(&self) -> String {
        format!(
            "{}/{}",
            self.destination.provider_id, self.destination.model_id
        )
    }

    fn validate(&self) -> anyhow::Result<()> {
        let qualified_model = self.qualified_model();
        anyhow::ensure!(
            self.request_profile.qualified_model == qualified_model,
            "Destination preparation request profile belongs to another model"
        );
        anyhow::ensure!(
            self.request_profile.provider_id == self.destination.provider_id
                && self.request_profile.endpoint_kind == self.destination.endpoint_kind
                && self.request_profile.model_revision == self.destination.model_revision,
            "Destination preparation identities do not match the request profile"
        );
        anyhow::ensure!(
            self.budget_contract.destination_model == qualified_model,
            "Destination preparation budget belongs to another model"
        );
        anyhow::ensure!(
            self.budget_contract.destination_endpoint_fingerprint
                == self.request_profile.endpoint_fingerprint,
            "Destination preparation budget belongs to another endpoint"
        );
        anyhow::ensure!(
            self.request_profile.output_ceiling == Some(self.budget_contract.output_ceiling),
            "Destination preparation output ceiling does not match its budget"
        );
        use crate::uar::runtime::context::{
            budget::WireContract, token_service::SerializedCountingContract,
        };
        anyhow::ensure!(
            (self.budget_contract.counting == SerializedCountingContract::ExactCl100kJsonV1
                && self.budget_contract.wire == WireContract::SyntheticOpenAiCompatibleChatV1)
                || self.budget_contract.bounded_image_wire_model() == Some(self.request_profile.wire_model.as_str()),
            "Destination preparation has no validated counting contract"
        );
        crate::uar::runtime::context::budget::input_allowance_for_limits(
            &self.budget_contract.limits,
        )
        .map_err(|outcome| anyhow::anyhow!("Invalid destination capacity contract: {outcome:?}"))?;
        anyhow::ensure!(
            self.budget_contract.limits.context_tokens > 0,
            "Destination preparation requires a known positive capacity"
        );
        super::prompt_dialect::PromptTemplateResolver::new(vec![self.template.clone()]).resolve(
            &self.destination,
            None,
            &super::prompt_dialect::TemplateOverridePolicy::default(),
        )?;
        Ok(())
    }
}

/// Immutable destination contracts captured by the trusted run host.
#[derive(Debug, Clone, Default)]
pub struct DestinationRequestPreparations {
    profiles: BTreeMap<String, DestinationRequestPreparation>,
}

impl DestinationRequestPreparations {
    /// Validate and index exact destination profiles.
    pub fn new(profiles: Vec<DestinationRequestPreparation>) -> anyhow::Result<Self> {
        let mut indexed = BTreeMap::new();
        for profile in profiles {
            profile.validate()?;
            let model = profile.qualified_model();
            anyhow::ensure!(
                indexed.insert(model.clone(), profile).is_none(),
                "Duplicate destination preparation for model `{model}`"
            );
        }
        Ok(Self { profiles: indexed })
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    pub(crate) fn matching(&self, matches: impl Fn(&str) -> bool) -> Self {
        Self { profiles: self.profiles.iter().filter(|(model, _)| matches(model))
            .map(|(model, profile)| (model.clone(), profile.clone())).collect() }
    }

    /// Return only a host-installed, validated destination contract. Catalog
    /// metadata and tokenizer lookup never manufacture one.
    #[must_use]
    pub fn budget_contract(
        &self,
        model: &str,
    ) -> Option<&crate::uar::runtime::context::budget::RequestBudgetContract> {
        self.profiles
            .get(model)
            .map(|profile| &profile.budget_contract)
    }

    fn prepare(
        &self,
        model: &str,
        mut request: LlmRequest,
        canonical_messages: &[serde_json::Value],
        fragments: &[crate::uar::runtime::prompt::PromptFragment],
        continuity: Option<&ProtectedContinuity>,
        replace_leading_system: bool,
        cached_rendering: Option<String>,
        skill_budget: Option<crate::config::SkillReattachmentBudget>,
    ) -> anyhow::Result<LlmRequest> {
        let profile = self
            .profiles
            .get(model)
            .ok_or_else(|| anyhow::anyhow!("No exact request preparation for `{model}`"))?;
        if let Some(continuity) = continuity {
            anyhow::ensure!(
                profile.compatible_continuity.contains(continuity),
                "Destination `{model}` is incompatible with protected continuity `{}/{}/{}`",
                continuity.provider_id,
                continuity.endpoint_kind,
                continuity.protocol_revision
            );
        }
        let options = profile.template.validate_fragments(fragments)?;
        let (skills, prefix): (Vec<_>, Vec<_>) = fragments.iter().cloned().partition(|fragment|
            fragment.section == crate::uar::runtime::prompt::PromptSection::ActiveSkills
                && fragment.retention == crate::uar::runtime::prompt::Retention::Reclaimable);
        let rendered = cached_rendering.unwrap_or_else(||
            crate::uar::runtime::prompt::render_with_options(&prefix, options));
        let system = serde_json::json!({"role": "system", "content": rendered});
        let mut messages = canonical_messages.to_vec();
        if replace_leading_system && messages
            .first()
            .and_then(|message| message.get("role"))
            .and_then(serde_json::Value::as_str)
            == Some("system")
        {
            messages[0] = system;
        } else {
            messages.insert(0, system);
        }
        if !replace_leading_system {
            anyhow::ensure!(messages.get(1..) == Some(canonical_messages), "protected_history_overflow");
        }
        if !skills.is_empty() {
            let rendered = crate::uar::runtime::skills::retention::render_bounded_bodies(
                &skills, model, skill_budget.ok_or_else(|| anyhow::anyhow!("skill_budget_unavailable"))?, options,
            )?;
            let at = crate::uar::runtime::skills::retention::insertion_index(messages.len(),
                messages.last().is_some_and(|message| message["role"] == "user"));
            messages.insert(at, serde_json::json!({"role":"system","content":rendered}));
        }
        request.messages = messages;
        request.extra_params.clone_from(&profile.exact_settings);
        if let Some(cap) = &mut request.output_token_cap {
            *cap = (*cap).min(u32::try_from(profile.budget_contract.limits.output_tokens)?);
        }
        request.budget_contract = Some(profile.budget_contract.clone());
        if let (Some(cap), Some(contract)) =
            (request.output_token_cap, &mut request.budget_contract)
        {
            contract.limits.output_tokens = contract.limits.output_tokens.min(i64::from(cap));
        }

        Ok(request)
    }
}

#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for Orchestrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Orchestrator")
            .field("model", &self.llm_config.model)
            .field("mcp", &"McpRegistry")
            .finish()
    }
}

impl Orchestrator {
    async fn prepare_and_admit_tool(
        &self,
        model_tool_call_id: String,
        descriptor: &crate::uar::tools::descriptor::ToolDescriptor,
        validated_arguments: serde_json::Value,
        call_index: usize,
    ) -> anyhow::Result<crate::uar::runtime::tool_admission::AdmittedToolInvocation> {
        self.prepare_and_admit_tool_with_history(
            model_tool_call_id,
            descriptor,
            validated_arguments,
            call_index,
            None,
        )
        .await
    }

    async fn prepare_and_admit_tool_with_history(
        &self,
        model_tool_call_id: String,
        descriptor: &crate::uar::tools::descriptor::ToolDescriptor,
        validated_arguments: serde_json::Value,
        call_index: usize,
        checkpoint_history: Option<Vec<Message>>,
    ) -> anyhow::Result<crate::uar::runtime::tool_admission::AdmittedToolInvocation> {
        use crate::uar::runtime::tool_admission::{
            HostAdmissionDisposition, LocalAdmissionDisposition, ToolApprovalRequest,
        };

        if model_tool_call_id.trim().is_empty() {
            anyhow::bail!("Provider native tool call identity is missing");
        }

        let admission_owner = self
            .native_skills
            .get(&descriptor.provider_name)
            .await
            .map_or(
                crate::uar::persistence::tool_admission::AdmissionOwner::PairedHost,
                |handler| handler.admission_owner(),
            );
        let prepared = self.tool_admission.prepare_owned(
            model_tool_call_id,
            descriptor,
            validated_arguments,
            call_index,
            admission_owner,
        );
        let host = self
            .tool_admission
            .prepare_host(Arc::clone(&prepared))
            .await
            .map_err(|error| if error.is::<KnowledgeBlocked>() { KnowledgeBlocked.into() } else { anyhow::anyhow!("Host preparation failed: {error}") })?;
        if host.host_disposition == HostAdmissionDisposition::Deny {
            anyhow::bail!("Tool call is denied by the host policy");
        }
        let request = ToolApprovalRequest {
            invocation: Arc::clone(&prepared),
            admission_id: host.admission_id.clone(),
            host_requires_approval: host.host_disposition == HostAdmissionDisposition::Ask,
            action_display: host.action_display.clone(),
            checkpoint_history,
        };
        let local_disposition = match &self.tool_approval_gate {
            Some(gate) => match gate(request).await {
                ToolApprovalResult::Approved => LocalAdmissionDisposition::Approved,
                ToolApprovalResult::Allowed => LocalAdmissionDisposition::Allowed,
                ToolApprovalResult::GovernanceBypassed => {
                    LocalAdmissionDisposition::GovernanceBypassed
                }
                ToolApprovalResult::Rejected { reason } => {
                    self.tool_admission
                        .resolve(prepared, host, LocalAdmissionDisposition::Denied, false)
                        .await
                        .map_err(|error| anyhow::anyhow!("Host denial acknowledgment failed: {error}"))?;
                    return Err(anyhow::Error::msg(reason));
                }
                ToolApprovalResult::Cancelled { reason } => {
                    self.tool_admission
                        .cancel(
                            prepared.as_ref(),
                            &host.admission_id,
                            crate::uar::runtime::tool_admission::AdmissionCancellationReason::Cancelled,
                        )
                        .await
                        .map_err(|error| anyhow::anyhow!("Host cancellation failed: {error}"))?;
                    return Err(anyhow::Error::msg(reason));
                }
            },
            None if host.host_disposition == HostAdmissionDisposition::Auto => {
                LocalAdmissionDisposition::Allowed
            }
            None => {
                self.tool_admission
                    .cancel(
                        prepared.as_ref(),
                        &host.admission_id,
                        crate::uar::runtime::tool_admission::AdmissionCancellationReason::Invalidated,
                    )
                    .await
                    .map_err(|error| anyhow::anyhow!(
                        "Unavailable approval channel could not invalidate host authority: {error}"
                    ))?;
                anyhow::bail!("Tool call requires an unavailable approval channel");
            }
        };
        let admitted = self
            .tool_admission
            .resolve(prepared, host, local_disposition, true)
            .await
            .map_err(|error| anyhow::anyhow!("Host admission failed: {error}"))?
            .ok_or_else(|| anyhow::anyhow!("Host did not authorize the tool invocation"))?;
        if let Err(error) = self.tool_admission.claim(&admitted).await {
            // The admission runtime has already settled the exact withheld claim.
            if error.is::<KnowledgeBlocked>() || error.is::<DispatchOutcomeUnknown>() { return Err(error); }
            let cancellation = self
                .tool_admission
                .cancel(
                    admitted.prepared.as_ref(),
                    &admitted.host_receipt.admission_id,
                    crate::uar::runtime::tool_admission::AdmissionCancellationReason::Invalidated,
                )
                .await;
            return Err(match cancellation {
                Ok(_) => anyhow::anyhow!("Tool admission claim was refused or unconfirmed"),
                Err(_) => anyhow::anyhow!("Tool admission claim and cancellation are unconfirmed"),
            });
        }
        Ok(admitted)
    }

    /// The trusted host supplies data from a protected checkpoint. Every effect
    /// still receives a new descriptor, preparation, decision, claim and receipt.
    pub(crate) async fn execute_recovered_tool_call(
        &self,
        call: &crate::llm::ToolCall,
        call_index: usize,
        history: Vec<Message>,
    ) -> anyhow::Result<(String, String, ToolOutcome)> {
        let descriptors = self.assembled_descriptors().await?;
        let descriptor = descriptors
            .get(&call.function.name)
            .ok_or_else(|| anyhow::anyhow!("Recovered tool descriptor is unavailable"))?;
        anyhow::ensure!(
            !self.requires_sandbox(descriptor),
            "Recovered tool requires unavailable sandbox renewal"
        );
        let arguments = validate::validate(&descriptor.validator, &call.function.arguments)?;
        let admitted = self
            .prepare_and_admit_tool_with_history(
                call.id.clone(),
                descriptor,
                arguments,
                call_index,
                Some(history),
            )
            .await?;
        let outcome = self
            .execute_direct_tool(
                (1_u64 << 32) | call_index as u64,
                &admitted,
                descriptor.output_limit.unwrap_or(self.tool_output_policy),
            )
            .await;
        self.finish_tool_execution(&admitted, outcome).await
    }

    /// Replace the complete canonical history after host recovery produced real results.
    pub(crate) fn with_recovered_history_and_appends(mut self, history: Vec<Message>, appends: Vec<Message>) -> Self {
        if self.governed_history.is_some() {
            if let Some(canonical) = &mut self.canonical_history {
                canonical.extend(appends);
                if let Some((_, shadow_history)) = &mut self.shadow_turn {
                    shadow_history.clone_from(canonical);
                }
            }
            return self;
        }
        let unrendered = history
            .iter()
            .filter(|message| message.role != MessageRole::System)
            .cloned()
            .collect::<Vec<_>>();
        if let Some((_, shadow_history)) = &mut self.shadow_turn {
            *shadow_history = unrendered.clone();
        }
        self.canonical_history = Some(if self.destination_preparations.is_some() {
            unrendered
        } else {
            history
        });
        self
    }

    async fn require_current_skills(&self, projection: Option<&[crate::uar::runtime::prompt::PromptFragment]>) -> anyhow::Result<()> {
        if let Some(activation) = &self.skill_activation {
            let context = activation.context.lock().await;
            if let Some(fragments) = projection {
                context.revalidate_projection(fragments).await?;
            } else {
                context.revalidate().await?;
            }
        }
        Ok(())
    }

    fn record_skill_projection(&self, manifest: &mut serde_json::Value, model: &str, request: &LlmRequest,
        fragments: &[crate::uar::runtime::prompt::PromptFragment]) -> anyhow::Result<()> {
        if let Some(activation) = &self.skill_activation {
            let profiles = self.endpoint_settings_profiles.is_empty().then(|| self.destination_preparations.as_deref()).flatten();
            if let Some(receipt) = crate::uar::runtime::skills::retention::prepared_receipt(
                &request.messages, fragments, model, activation.budget, skill_render_options(model, profiles),
            )? {
                manifest["skill_reattachment"] = receipt;
                if request.budget_contract.is_some() && let Some(bindings) = &self.run_model_bindings {
                    bindings.verify_final_wire(model, request).map_err(|error| super::liter_driver::skill_budget_failure(error, true))?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn skill_failure(error: &anyhow::Error) -> Option<(&'static str, String)> {
        if let Some(blocked) = error.downcast_ref::<KnowledgeBlocked>() {
            return Some((KnowledgeBlocked::CODE, blocked.to_string()));
        }
        if let Some(refusal) = error.downcast_ref::<crate::uar::runtime::skills::retention::SkillBudgetOverflow>() {
            return Some(("skill_budget_overflow", refusal.to_string()));
        }
        if let Some(refusal) = error.downcast_ref::<crate::uar::runtime::skills::retention::SkillWireProjectionInvalid>() {
            return Some(("skill_projection_invalid", refusal.to_string()));
        }
        error.downcast_ref::<crate::uar::runtime::skills::activation::SkillActivationInvalidated>()
            .map(|refusal| ("skill_activation_invalidated", refusal.to_string()))
    }

    async fn ensure_tool_dispatch(
        &self,
        admitted: &crate::uar::runtime::tool_admission::AdmittedToolInvocation,
        execution_kind: ToolExecutionKind,
    ) -> anyhow::Result<()> {
        use crate::uar::runtime::tool_admission::AdmissionCancellationReason;
        #[cfg(feature = "bauar-native-admission-gate")]
        if self
            .native_admission_gate
            .checkpoint(admitted, execution_kind)
            .await
            .is_err()
        {
            let cancellation = self
                .tool_admission
                .cancel(
                    admitted.prepared.as_ref(),
                    &admitted.host_receipt.admission_id,
                    AdmissionCancellationReason::Invalidated,
                )
                .await;
            return Err(ToolDispatchBlocked(if cancellation.is_err() {
                "Native acceptance checkpoint failed; cancellation is unconfirmed"
            } else {
                "Native acceptance checkpoint failed"
            })
            .into());
        }
        let (message, reason) = if admitted.prepared.execution_kind != execution_kind
            || admitted.host_receipt.execution_kind != execution_kind
        {
            (
                "Tool admission executor kind mismatch",
                AdmissionCancellationReason::Invalidated,
            )
        } else if self.tool_admission.is_cancelled() {
            #[cfg(feature = "bauar-native-admission-gate")]
            self.native_admission_gate.observe_guard(admitted, true);
            (
                "Tool cancelled before dispatch",
                AdmissionCancellationReason::Cancelled,
            )
        } else {
            #[cfg(feature = "bauar-native-admission-gate")]
            self.native_admission_gate.observe_guard(admitted, false);
            return Ok(());
        };
        let cancellation = self
            .tool_admission
            .cancel(
                admitted.prepared.as_ref(),
                &admitted.host_receipt.admission_id,
                reason,
            )
            .await;
        Err(ToolDispatchBlocked(if cancellation.is_err() {
            "Tool dispatch blocked; cancellation is unconfirmed"
        } else {
            message
        })
        .into())
    }

    async fn dispatch_tool<F: std::future::Future>(
        &self, admitted: &crate::uar::runtime::tool_admission::AdmittedToolInvocation,
        kind: ToolExecutionKind, effect: F,
    ) -> anyhow::Result<F::Output> {
        self.ensure_tool_dispatch(admitted, kind).await?;
        self.tool_admission.dispatch(admitted, effect).await.map_err(|error| {
            if error.is::<DispatchOutcomeUnknown>() || error.is::<KnowledgeBlocked>() || error.is::<crate::uar::runtime::skills::activation::SkillActivationInvalidated>() { return error; }
            if error.is::<crate::uar::runtime::tool_admission::DispatchNotSubmitted>() {
                return ToolDispatchBlocked("Tool transport closed before submitting the command").into();
            }
            tracing::warn!(%error, "Tool dispatch commitment refused");
            ToolDispatchBlocked(if error.is::<crate::uar::runtime::tool_admission::DispatchDenied>() {
                "Tool action denied before dispatch"
            } else { "Tool dispatch or release could not be confirmed" }).into()
        })
    }

    async fn finish_tool_execution(
        &self,
        admitted: &crate::uar::runtime::tool_admission::AdmittedToolInvocation,
        outcome: anyhow::Result<(String, String, ToolOutcome)>,
    ) -> anyhow::Result<(String, String, ToolOutcome)> {
        if outcome
            .as_ref()
            .err()
            .is_some_and(tool_without_execution_receipt)
        {
            // Preserve the cancelled/unknown lifecycle; no body produced a
            // terminal execution result to acknowledge to the host.
            return outcome;
        }
        let succeeded = outcome
            .as_ref()
            .map(|(_, _, outcome)| *outcome)
            .unwrap_or(ToolOutcome::OutcomeUnknown);
        self.tool_admission
            .finish_outcome(admitted, succeeded.into())
            .await
            .map_err(|_| anyhow::anyhow!("Tool terminal receipt was not persisted"))?;
        outcome
    }

    async fn execute_direct_tool(
        &self,
        sequence: u64,
        admitted: &crate::uar::runtime::tool_admission::AdmittedToolInvocation,
        output_policy: crate::uar::runtime::context::truncate::TruncationPolicy,
    ) -> anyhow::Result<(String, String, ToolOutcome)> {
        let call_id = admitted.prepared.model_tool_call_id.as_str();
        let provider_name = admitted.prepared.provider_tool_name.as_str();
        let arguments = &admitted.prepared.validated_arguments;
        if let Some(native) = self.native_skills.get(provider_name).await {
            let context = self.native_execution_context(call_id);
            let execution = match self.dispatch_tool(admitted, ToolExecutionKind::RuntimeNative,
                crate::uar::runtime::native_skill::execute_native(Arc::clone(&native), arguments.clone(), &context))
                .await?
            {
                Ok(execution) => execution,
                Err(error) => {
                    let content = self
                        .preserve_terminal_tool_failure(
                            sequence,
                            call_id,
                            provider_name,
                            crate::uar::persistence::agent_threads::CanonicalReceiptSource::Native,
                            error.to_string(),
                        )
                        .await?;
                    return Ok((content.clone(), content, ToolOutcome::ApplicationFailed));
                }
            };
            let source = if provider_name == "terminal_exec" {
                crate::uar::persistence::agent_threads::CanonicalReceiptSource::Terminal
            } else {
                crate::uar::persistence::agent_threads::CanonicalReceiptSource::Native
            };
            let value = self
                .preserve_canonical_tool_result(
                    sequence,
                    call_id,
                    provider_name,
                    source,
                    ToolOutcome::Succeeded,
                    execution.value,
                    execution.canonical.raw_segments,
                    execution.canonical.acquisition_complete,
                    execution.canonical.observed_bytes,
                )
                .await?;
            let canonical = serde_json::to_string(&value)?;
            let display = native.format_result(&value, output_policy, &self.llm_config.model);
            Ok((canonical, display, ToolOutcome::Succeeded))
        } else {
            let source = if self.mcp.is_native_tool(provider_name) {
                crate::uar::persistence::agent_threads::CanonicalReceiptSource::Native
            } else {
                crate::uar::persistence::agent_threads::CanonicalReceiptSource::Mcp
            };
            let value = match self.call_mcp_tool(admitted).await {
                Ok(value) => value,
                Err(error) if tool_without_execution_receipt(&error) => return Err(error),
                Err(error) if self.mcp.is_native_tool(provider_name) => {
                    let content = self
                        .preserve_terminal_tool_failure(
                            sequence,
                            call_id,
                            provider_name,
                            source,
                            error.to_string(),
                        )
                        .await?;
                    return Ok((content.clone(), content, ToolOutcome::ApplicationFailed));
                }
                Err(error) => {
                    return self
                        .preserve_mcp_failure(sequence, call_id, provider_name, source, &error)
                        .await;
                }
            };
            let value = self
                .preserve_canonical_tool_result(
                    sequence,
                    call_id,
                    provider_name,
                    source,
                    ToolOutcome::Succeeded,
                    value,
                    Vec::new(),
                    true,
                    0,
                )
                .await?;
            let canonical = serde_json::to_string(&value)?;
            let display = crate::uar::runtime::context::truncate::formatted_truncate_for_model(
                &canonical,
                output_policy,
                &self.llm_config.model,
            );
            Ok((canonical, display, ToolOutcome::Succeeded))
        }
    }

    /// Create a new orchestrator with the given LLM config, MCP registry, and native skill registry.
    ///
    /// Uses `LiterLlmDriver` backed by liter-llm's `DefaultClient` for all
    /// 142+ providers with unified tool-call normalization.
    /// # Errors
    ///
    /// Returns an error if the underlying LLM client cannot be constructed.
    #[allow(dead_code)]
    pub fn new(
        llm_config: LlmConfig,
        mcp: Arc<McpRegistry>,
        native_skills: Arc<NativeSkillRegistry>,
    ) -> anyhow::Result<Self> {
        let mut capture = crate::uar::runtime::turn::host::RunSecretScrubber::default();
        let driver = build_driver_captured(&llm_config, &mut capture)?;
        Ok(Self::from_driver(llm_config, mcp, native_skills, driver).with_secret_scrubber(capture))
    }

    /// Create a new orchestrator with a host-supplied LLM driver.
    ///
    /// This is the embedding seam for environments that own a local model
    /// runtime outside UAR, such as KnowMe mobile. UAR still owns the agent
    /// loop, tool governance, skills, and normalized events; the host-supplied
    /// driver only provides model streaming.
    #[must_use]
    pub fn from_driver(
        llm_config: LlmConfig,
        mcp: Arc<McpRegistry>,
        native_skills: Arc<NativeSkillRegistry>,
        driver: Arc<dyn LlmDriver>,
    ) -> Self {
        Self {
            primary_destination: llm_config.model.clone(),
            llm_config,
            mcp,
            driver,
            model_usage: ModelUsageObservation::default(),
            tool_identity_rejected: None,
            fallback_drivers: Vec::new(),
            failover_config: FailoverConfig::default(),
            health_monitor: None,
            native_skills,
            tool_approval_gate: None,
            tool_offer_policy: ToolOfferPolicy::default(),
            tool_admission: Arc::new(
                crate::uar::runtime::tool_admission::ToolAdmissionRuntime::standalone_ephemeral(),
            ),
            #[cfg(feature = "bauar-native-admission-gate")]
            native_admission_gate: Arc::new(Default::default()),
            sandbox_runner: None,
            sandbox_scope: None,
            terminal_scope: None,
            artifact_collector: None,
            thread_policy: None,
            tool_execution_mode: crate::uar::domain::artifact::ToolExecutionMode::default(),
            resilience_policy: crate::uar::settings::resilience_policy::ResiliencePolicy::default(),
            tool_output_policy: crate::uar::runtime::context::truncate::TruncationPolicy::default(),
            cache_strategy: None,
            prefix_cache: None,
            provider_knowledge: None,
            defer_knowledge_answer: false,
            request_budget_contract: None,
            destination_preparations: None,
            destination_admission: None,
            finite_accounting_requires_proven_image_bound: false,
            fallback_context_windows: BTreeMap::new(),
            endpoint_settings_profiles: BTreeMap::new(),
            canonical_history: None,
            canonical_fragments: None,
            protected_continuity: None,
            skill_activation: None,
            resolved_turn: None,
            mcp_preflight: None,
            shadow_turn: None,
            world_state: None,
            canonical_receipt_store: None,
            secret_scrubber: Default::default(),
            team_model_handoff: None,
            client_graph_state: None,
            client_tool_budget: None,
            run_model_bindings: None,
            governed_history: None,
            memory_context_observation: None,
        }
    }

    #[must_use]
    pub(crate) fn with_primary_destination(mut self, destination: &str) -> Self {
        self.primary_destination = destination.to_owned();
        self
    }

    /// Bind a fresh run's observational usage without changing accounting.
    pub(crate) fn with_model_usage(mut self, usage: ModelUsageObservation) -> Self {
        self.model_usage = usage;
        self
    }

    /// Observe an invalid provisional batch before it can become recovery history.
    pub(crate) fn with_tool_identity_rejection(
        mut self,
        rejected: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.tool_identity_rejected = Some(rejected);
        self
    }

    /// Observe inclusion without changing prompt preparation or dispatch authority.
    #[must_use]
    pub(crate) fn with_memory_context_observation(
        mut self,
        provenance: Option<crate::uar::memory::context_builder::MemoryContextProvenance>,
        fragment: Option<String>,
    ) -> Self {
        self.memory_context_observation = provenance.zip(fragment).and_then(
            |(provenance, marked_fragment)| {
                (provenance.status
                    == crate::uar::memory::context_builder::MemoryContextStatus::SelectedPrepared
                    && !provenance.memory_ids.is_empty()
                    && !marked_fragment.is_empty())
                .then_some(MemoryContextObservation {
                    provenance,
                    marked_fragment,
                })
            },
        );
        self
    }

    fn prepared_memory_submission(
        &self,
        model: &str,
        request: &LlmRequest,
    ) -> anyhow::Result<Option<NormalizedEvent>> {
        let Some(observation) = &self.memory_context_observation else {
            return Ok(None);
        };
        if !prepared_system_contains(request, &observation.marked_fragment) {
            return Ok(None);
        }
        let content = serde_json::to_vec(&serde_json::json!({
            "messages": request.messages,
            "anthropic_system": request.anthropic_system,
        }))
        .map_err(|_| anyhow::anyhow!("Memory submission receipt serialization failed"))?;
        Ok(Some(NormalizedEvent::MemoryContextSubmitted {
            memory_ids: observation.provenance.memory_ids.clone(),
            retrieval_method: observation.provenance.retrieval_method.clone(),
            request_content_sha256: Sha256::digest(content)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            model: model.to_owned(),
        }))
    }

    /// Share host-owned activations without persisting their reclaimable bodies
    /// in the history that compaction summarizes.
    #[must_use]
    pub(crate) fn with_team_model_handoff(
        mut self,
        binding: Option<crate::uar::runtime::turn::CollaborationRunBinding>,
    ) -> Self {
        self.team_model_handoff = binding;
        self
    }

    pub fn with_skill_activation(
        mut self,
        context: Arc<
            tokio::sync::Mutex<crate::uar::runtime::skills::activation::ActivationContext>,
        >,
        strategy: crate::uar::context::ContextStrategy,
        model: String,
        context_limit: usize,
        budget: crate::config::SkillReattachmentBudget,
    ) -> Self {
        self.skill_activation = Some(SkillActivationRuntime {
            context,
            summary: None,
            strategy,
            model,
            context_limit,
            budget,
        });
        self
    }

    pub(crate) fn with_skill_summary(mut self, driver: Option<Arc<dyn LlmDriver>>,
        allowance: Option<crate::uar::runtime::context::budget::AuxiliaryRequestAllowance>) -> Self {
        if let Some(activation) = &mut self.skill_activation {
            activation.summary = driver.zip(allowance);
        }
        self
    }

    /// Attach a trusted-host-resolved final-wire budget contract to every
    /// request preparation performed by this orchestrator.
    #[must_use]
    pub fn with_request_budget_contract(
        mut self,
        contract: crate::uar::runtime::context::budget::RequestBudgetContract,
    ) -> Self {
        self.request_budget_contract = Some(contract);
        self
    }

    /// Attach exact destination contracts and the immutable canonical history
    /// from which every initial, retry, failover, graph, resume and loop request
    /// is prepared.
    #[must_use]
    pub fn with_destination_preparations(
        mut self,
        preparations: Arc<DestinationRequestPreparations>,
        canonical_history: Vec<Message>,
        canonical_fragments: Vec<crate::uar::runtime::prompt::PromptFragment>,
    ) -> Self {
        self.destination_preparations = Some(preparations);
        self.canonical_history = Some(canonical_history);
        self.canonical_fragments = Some(canonical_fragments);
        self
    }

    /// Attach the host-captured destination authority used after every final
    /// attempt preparation and immediately before opening a driver stream.
    #[must_use]
    pub(crate) fn with_destination_admission(
        mut self,
        admission: Arc<super::router::DestinationAdmission>,
    ) -> Self {
        self.destination_admission = Some(admission);
        self
    }

    /// Carry the host's finite-accounting rule to every final prepared send.
    /// This is a policy input, not an inference from image encoding or model
    /// metadata.
    #[must_use]
    pub(crate) fn with_finite_accounting_requires_proven_image_bound(
        mut self,
        required: bool,
    ) -> Self {
        self.finite_accounting_requires_proven_image_bound = required;
        self
    }

    pub(crate) fn with_run_model_bindings(mut self, bindings: crate::uar::runtime::turn::bindings::RunModelBindings) -> Self {
        self.run_model_bindings = Some(Arc::new(bindings));
        self
    }

    pub(crate) fn with_governed_history(mut self, history: Option<crate::uar::runtime::context::reduce::GovernedHistory>) -> Self {
        self.governed_history = history;
        self
    }

    async fn admit_prepared_user_attempt(
        &self,
        destination: &str,
        request: &mut LlmRequest,
    ) -> anyhow::Result<()> {
        let requirements = super::router::requirements_for_final_request_with_explicit_reasoning(
            request,
            self.llm_config
                .reasoning_effort
                .is_some_and(|effort| effort.thinking_budget().is_some()),
        )
        .map_err(|_| super::router::DestinationAdmissionError::InvalidFinalRequest)?;
        let requires_image_bound = self.finite_accounting_requires_proven_image_bound && requirements.needs_vision;
        if requires_image_bound && (self.destination_admission.is_none() || !self.run_model_bindings.as_ref()
            .is_some_and(|bindings| bindings.has_bounded_image_binding(destination)))
        {
            return Err(super::router::DestinationAdmissionError::UnprovenImageBoundForFiniteAccounting.into());
        }
        if self.governed_history.is_some() {
            anyhow::ensure!(self.destination_admission.is_some() && self.run_model_bindings.is_some()
                && request.budget_contract.is_some(), "protected_history_preparation_unavailable");
        }
        let Some(admission) = &self.destination_admission else {
            return Ok(());
        };
        admission
            .admit(destination, &requirements)
            .await?
            .restrict_output(request);
        if let Some(bindings) = &self.run_model_bindings {
            let fit = async {
                if requires_image_bound {
                    bindings.verify_bounded_image(destination, request)?;
                } else if self.governed_history.is_some() {
                    bindings.verify_final_wire(destination, request)?;
                }
                bindings.check_prepared(destination, request).await
            }.await;
            if let Err(error) = fit {
                let active = match &self.skill_activation {
                    Some(activation) => !activation.context.lock().await.active().is_empty(),
                    None => false,
                };
                return Err(super::liter_driver::skill_budget_failure(error, active));
            }
        }
        Ok(())
    }

    fn is_destination_admission_failure(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<super::router::DestinationAdmissionError>()
            .is_some()
    }

    async fn select_prepared_root(
        &mut self, source: &LlmRequest, canonical: &[serde_json::Value],
        fragments: &[crate::uar::runtime::prompt::PromptFragment], excluded: &std::collections::BTreeSet<String>,
        last_refusal: Option<anyhow::Error>,
    ) -> anyhow::Result<Option<PreparedPacket>> {
        let Some(bindings) = self.run_model_bindings.clone() else { return Ok(None) };
        if bindings.initial_ranking.is_none() && bindings.classifier.is_none() { return Ok(None); }
        let mut prepared = BTreeMap::new();
        let mut refusal = last_refusal;
        let mut count_refusal = None;
        let mut lookups = BTreeMap::new();
        let fit_candidate = async |model: &str, config: &LlmConfig, source: LlmRequest| -> anyhow::Result<PreparedPacket> {
            let destination = bindings.routing(model).ok_or(super::router::DestinationAdmissionError::OutsideCapturedScope)?;
            let mut candidate = self.clone();
            candidate.primary_destination = model.to_owned();
            candidate.llm_config = config.clone();
            candidate.llm_config.reasoning_effort = self.llm_config.reasoning_effort;
            candidate.llm_config.thinking_budget = self.llm_config.thinking_budget;
            bindings.budget().check_modeled(destination, super::task_classifier::ModeledAttemptRole::Root)?;
            let (mut request, lookup) = candidate.prepare_user_attempt(model, source, canonical, fragments).await?;
            candidate.admit_prepared_user_attempt(model, &mut request).await?;
            if request.budget_contract.is_some() {
                bindings.verify_final_wire(model, &request).map_err(|error| super::liter_driver::skill_budget_failure(error,
                    fragments.iter().any(|f| f.retention == crate::uar::runtime::prompt::Retention::Reclaimable && f.authority == crate::uar::runtime::prompt::Authority::Skill)))?;
            }
            Ok((request, lookup))
        };
        if let Some(ranking) = &bindings.initial_ranking {
            for (model, (config, _)) in &ranking.connections {
                if excluded.contains(model) { continue; }
                let mut source = source.clone();
                let contract = bindings.preparations.as_ref().and_then(|profiles| profiles.budget_contract(model));
                source.output_token_cap = ranking.requested_output_cap.or_else(|| contract.and_then(|budget|
                    u32::try_from(budget.limits.output_tokens).ok())).or(source.output_token_cap);
                source.extra_params = Self::dialect_parameters(config, self.llm_config.reasoning_effort,
                    self.llm_config.thinking_budget, canonical.len() > 1);
                match fit_candidate(model, config, source).await {
                    Ok((request, lookup)) => { lookups.insert(model.clone(), lookup); prepared.insert(model.clone(), request); }
                    Err(error) if error.downcast_ref::<KnowledgeBlocked>().is_some() => return Err(error),
                    Err(error) if super::router::DestinationAdmissionError::requires_image_bound(&error) => {
                        count_refusal = Some(error);
                    }
                    Err(error) => { refusal = Some(error); }
                }
            }
        } else {
            let model = &self.primary_destination;
            let (packet, lookup) = fit_candidate(model, &self.llm_config, source.clone()).await?;
            lookups.insert(model.clone(), lookup);
            prepared.insert(model.clone(), packet);
        }
        self.require_current_skills(Some(fragments)).await?;
        // An unrelated candidate can fail a modeled limit before it reaches
        // image admission. Keep the image refusal if no candidate prepared.
        let refusal = if prepared.is_empty() { count_refusal.or(refusal) } else { refusal };
        let (model, request) = bindings.choose_prepared(prepared, refusal).await?;
        let lookup = lookups.remove(&model).flatten();
        let Some(ranking) = &bindings.initial_ranking else { return Ok(Some((request, lookup))) };
        let (config, _) = &ranking.connections[&model];
        let driver = bindings.initial_driver(&model).ok_or(super::router::DestinationAdmissionError::OutsideCapturedScope)?;
        let effort = self.llm_config.reasoning_effort;
        let thinking = self.llm_config.thinking_budget;
        self.llm_config = config.clone();
        self.llm_config.reasoning_effort = effort;
        self.llm_config.thinking_budget = thinking;
        self.primary_destination.clone_from(&model);
        self.driver = driver;
        self.request_budget_contract = request.budget_contract.clone();
        if !ranking.fallback_order.is_empty() {
            self.fallback_drivers = ranking.fallback_order.iter().filter(|fallback| *fallback != &model).filter_map(|fallback| {
                Some(FailoverTarget { model: fallback.clone(), provider_id: super::registry::split_model_string_pub(fallback).0,
                    driver: bindings.initial_driver(fallback)? })
            }).collect();
            self.failover_config.enabled = !self.fallback_drivers.is_empty();
        }
        if let Some(activation) = &mut self.skill_activation {
            activation.model.clone_from(&model);
            if let Some(contract) = &request.budget_contract {
                activation.context_limit = usize::try_from(contract.limits.context_tokens)?;
            }
        }
        Ok(Some((request, lookup)))
    }

    fn dialect_parameters(config: &LlmConfig, effort: Option<crate::config::ReasoningEffort>,
        thinking_budget: Option<u32>, multi_turn: bool) -> Option<serde_json::Value> {
        if config.host_supplied_connection && config.host_provider_kind.as_deref() == Some("openai_compatible") {
            return None;
        }
        let parameters = super::prompt_dialect::PromptDialectEngine::new().request_params(
            &config.model, super::prompt_dialect::DialectRequest {
                wants_reasoning: thinking_budget.is_some(), multi_turn,
                hard: thinking_budget.unwrap_or(0) > 4096, effort,
            },
        );
        parameters.as_object().is_some_and(|object| !object.is_empty()).then_some(parameters)
    }

    /// Bind opaque provider continuity retained by the trusted host.
    #[must_use]
    pub fn with_protected_continuity(mut self, continuity: ProtectedContinuity) -> Self {
        self.protected_continuity = Some(continuity);
        self
    }

    /// Record the context window of each failover destination so a fallback
    /// request is fitted to its own window, or refused, before dispatch.
    #[must_use]
    pub fn with_fallback_context_windows(mut self, windows: BTreeMap<String, usize>) -> Self {
        self.fallback_context_windows = windows;
        self
    }

    /// Fit a failover request to the destination's own context window.
    ///
    /// The primary's request was reduced to the primary's window. This applies
    /// the same history reducer to the fallback's window: optional history is
    /// displaced by the declared strategy, the pinned system message and tool
    /// groups are preserved, and a request that still cannot fit is refused
    /// before any provider call. Destinations with an exact installed contract
    /// are counted by their leaf driver, and destinations with no known window
    /// keep the unbudgeted behavior. Counts are tokenizer estimates, not a
    /// final-wire guarantee. Reduction never calls a model during failover.
    ///
    /// # Errors
    /// [`FallbackBudgetRefusal`] when the request cannot fit the window.
    async fn fit_fallback_request(
        &self,
        model: &str,
        source: &LlmRequest,
    ) -> anyhow::Result<(LlmRequest, Option<serde_json::Value>)> {
        use crate::uar::runtime::context::reduce::{
            RESPONSE_RESERVE_TOKENS, ReduceHistoryError, reduce_history_with_input_allowance,
            tool_definition_tokens,
        };
        use crate::uar::runtime::context::token_service::TokenService;

        let has_exact_contract = self
            .destination_preparations
            .as_ref()
            .and_then(|preparations| preparations.budget_contract(model))
            .is_some();
        anyhow::ensure!(self.governed_history.is_none() || has_exact_contract,
            "protected_history_preparation_unavailable");
        let Some(window) = self.fallback_context_windows.get(model).copied() else {
            return Ok((source.clone(), None));
        };
        if has_exact_contract {
            return Ok((source.clone(), None));
        }
        // Reserve the destination's downward output limit before displacing
        // history. Exact preparations above must install their own contract
        // before admission; the primary contract is not their capacity claim.
        // This estimate does not replace fresh admission after preparation.
        let mut fitted = source.clone();
        self.admit_prepared_user_attempt(model, &mut fitted).await?;
        let refuse = |error: &ReduceHistoryError| {
            anyhow::Error::new(FallbackBudgetRefusal {
                code: error.code(),
                message: error.to_string(),
            })
        };
        let reserved_output = fitted
            .output_token_cap
            .map_or(RESPONSE_RESERVE_TOKENS, |cap| cap as usize);
        let tool_tokens = tool_definition_tokens(model, &source.tools);
        let fixed_tokens = reserved_output.saturating_add(tool_tokens);
        if fixed_tokens >= window {
            return Err(refuse(&ReduceHistoryError::FixedRequestOverflow {
                required_tokens: fixed_tokens,
                tool_tokens,
                world_tokens: 0,
                output_tokens: reserved_output,
                context_limit: window,
            }));
        }
        let input_allowance = window - fixed_tokens;
        let messages = serde_json::from_value::<Vec<Message>>(serde_json::Value::Array(
            source.messages.clone(),
        ))?;
        let required_before = TokenService::count_messages(model, &messages);
        let report = |required_tokens: usize, removed: usize, saved: usize| {
            serde_json::json!({
                "context_window": window,
                "input_allowance": input_allowance,
                "reserved_output_tokens": reserved_output,
                "tool_definition_tokens": tool_tokens,
                "required_input_tokens": required_tokens,
                "counting": "estimated",
                "displaced": removed > 0,
                "messages_removed": removed,
                "tokens_saved": saved,
            })
        };
        if required_before > input_allowance && let Some(activation) = &self.skill_activation
            && !activation.context.lock().await.active().is_empty() {
            // Generic fallback trimming could evict an already attached instruction.
            return Err(crate::uar::runtime::skills::retention::SkillBudgetOverflow {
                scope: "fallback_input", required: required_before, limit: input_allowance,
            }.into());
        }
        if required_before <= input_allowance {
            return Ok((fitted, Some(report(required_before, 0, 0))));
        }
        let strategy = self
            .skill_activation
            .as_ref()
            .map_or(crate::uar::context::ContextStrategy::Auto, |activation| {
                activation.strategy.clone()
            });
        let (reduced, reduction) = reduce_history_with_input_allowance(
            messages,
            &strategy,
            model,
            input_allowance,
            None,
            None,
            &[],
        )
        .await
        .map_err(|error| refuse(&error))?;
        let required_after = TokenService::count_messages(model, &reduced);
        let (removed, saved) = reduction.context_action.map_or(
            (0, required_before.saturating_sub(required_after)),
            |action| (action.messages_removed, action.tokens_saved),
        );
        fitted.messages = reduced
            .iter()
            .map(|message| serde_json::json!(message))
            .collect();
        Ok((fitted, Some(report(required_after, removed, saved))))
    }

    #[must_use]
    pub fn with_endpoint_settings_profiles(
        mut self,
        profiles: BTreeMap<String, super::EndpointRequestProfile>,
    ) -> Self {
        self.endpoint_settings_profiles = profiles;
        self
    }

    async fn prepare_attempt(
        &self,
        model: &str,
        mut request: LlmRequest,
        canonical_messages: &[serde_json::Value],
        fragments: &[crate::uar::runtime::prompt::PromptFragment],
    ) -> anyhow::Result<PreparedPacket> {
        for message in &mut request.messages {
            self.secret_scrubber
                .project_canonical_message_json(message)?;
        }
        let mut canonical_messages = canonical_messages.to_vec();
        for message in &mut canonical_messages {
            self.secret_scrubber
                .project_canonical_message_json(message)?;
        }
        let mut projected = fragments.to_vec();
        self.secret_scrubber.project_fragments(&mut projected);
        anyhow::ensure!(fragments.iter().zip(&projected).all(|(original, visible)|
            original.section != crate::uar::runtime::prompt::PromptSection::ActiveSkills
                || original.content == visible.content), crate::uar::runtime::skills::activation::SkillActivationInvalidated);
        let fragments = projected;
        let active = fragments.iter().filter(|f| f.section == crate::uar::runtime::prompt::PromptSection::ActiveSkills
            && f.retention == crate::uar::runtime::prompt::Retention::Reclaimable).cloned().collect::<Vec<_>>();
        if !active.is_empty() && (self.destination_preparations.is_none() || !self.endpoint_settings_profiles.is_empty()) {
            let activation = self.skill_activation.as_ref().ok_or(crate::uar::runtime::skills::activation::SkillActivationInvalidated)?;
            let dialect = super::prompt_dialect::PromptDialect::detect(model);
            let rendered = crate::uar::runtime::skills::retention::render_bounded_bodies(&active, model, activation.budget,
                crate::uar::runtime::prompt::RenderOptions {
                    prefers_xml_envelope: dialect.prefers_xml_envelope(), markdown_averse: dialect.markdown_averse(),
                })?;
            request.messages.clone_from(&canonical_messages);
            let at = crate::uar::runtime::skills::retention::insertion_index(request.messages.len(),
                request.messages.last().is_some_and(|message| message["role"] == "user"));
            request.messages.insert(at, serde_json::json!({"role":"system","content":rendered}));
            let history: Vec<Message> = serde_json::from_value(serde_json::Value::Array(request.messages.clone()))?;
            let window = self.fallback_context_windows.get(model).copied().unwrap_or(activation.context_limit);
            let output = request.output_token_cap.map_or(crate::uar::runtime::context::reduce::RESPONSE_RESERVE_TOKENS, |cap| cap as usize);
            let limit = window.saturating_sub(output).saturating_sub(crate::uar::runtime::context::reduce::tool_definition_tokens(model, &request.tools));
            let required = crate::uar::runtime::context::token_service::TokenService::count_messages(model, &history);
            if required > limit {
                return Err(crate::uar::runtime::skills::retention::SkillBudgetOverflow { scope: "request_input", required, limit }.into());
            }
        }
        if !self.endpoint_settings_profiles.is_empty() {
            let profile = self
                .endpoint_settings_profiles
                .get(model)
                .ok_or_else(|| anyhow::anyhow!("TEAM_PROFILE_UNSUPPORTED"))?;
            anyhow::ensure!(
                profile.qualified_model == model,
                "TEAM_ROUTE_PROFILE_MISMATCH"
            );
            // The registered narrow profile has only off reasoning. Never inject
            // family or multi-turn parameters into this captured destination.
            request.extra_params = None;
            request.thinking_config = None;
            request.budget_contract = None;
            return Ok((request, None));
        }
        match &self.destination_preparations {
            Some(preparations) => {
                let (cached, lookup) = if let (Some(cache), Some(profile), Some(binding)) = (&self.prefix_cache, preparations.profiles.get(model),
                    self.run_model_bindings.as_ref().and_then(|bindings| bindings.routing(model))) {
                    let (cached, lookup) = cache.lookup(profile, &binding.connection_fingerprint, &fragments, self.provider_knowledge.as_ref()).await?;
                    (cached, Some(lookup))
                } else { (None, None) };
                let prepared = preparations.prepare(model, request, &canonical_messages, &fragments,
                    self.protected_continuity.as_ref(), self.governed_history.is_none(), cached,
                    self.skill_activation.as_ref().map(|activation| activation.budget))?;
                Ok((prepared, lookup))
            }
            None => Ok((request, None)),
        }
    }

    /// Only public turn inference gets the caller's output contract. Private
    /// summarization/title inference continues to use prepare_attempt directly.
    async fn prepare_user_attempt(
        &self,
        model: &str,
        request: LlmRequest,
        canonical_messages: &[serde_json::Value],
        fragments: &[crate::uar::runtime::prompt::PromptFragment],
    ) -> anyhow::Result<PreparedPacket> {
        let (mut request, lookup) = self.prepare_attempt(model, request, canonical_messages, fragments).await?;
        if let Some(format) = self
            .resolved_turn
            .as_ref()
            .and_then(|turn| turn.response_format())
        {
            format.validate()?;
            // The native Anthropic driver has no response-format wire field.
            // Do not let its ignored extra_params become a successful fallback.
            let provider = if model == self.primary_destination {
                self.llm_config
                    .host_provider_kind
                    .as_deref()
                    .or(self.llm_config.resolved_provider_id.as_deref())
                    .unwrap_or_else(|| super::detect_provider(model))
            } else {
                super::detect_provider(model)
            };
            anyhow::ensure!(
                !format.is_structured() || provider != "anthropic",
                "provider capability error: response_format is unsupported by the captured Anthropic path"
            );
            let projected = self
                .secret_scrubber
                .project_json_text(&serde_json::to_string(format)?);
            let projected: super::response_format::ResponseFormat =
                serde_json::from_str(&projected)?;
            projected.validate()?;
            request
                .extra_params
                .get_or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("Request parameters must be an object"))?
                .insert("response_format".into(), serde_json::to_value(projected)?);
        }
        Ok((request, lookup))
    }

    fn attempt_manifest(&self, model: &str, request: &LlmRequest) -> serde_json::Value {
        if let Some(profile) = self.endpoint_settings_profiles.get(model) {
            return serde_json::json!({
                "schema_version": "uar.attempt-manifest.v1",
                "destination_model": model, "wire_model_alias": profile.wire_model,
                "profile": {"id":profile.profile_id,"revision":profile.profile_revision},
                "settings_revision":profile.settings_revision,
                "reasoning":{"mode":"off"},
                "budgeting":{"label":"settings-only","contract_present":false,"fit_guarantee":false},
            });
        }
        destination_attempt_manifest(self.destination_preparations.as_deref(), model, request)
    }

    fn prepared_attempt_context(&self, model: &str, request: &LlmRequest,
        fragments: &[crate::uar::runtime::prompt::PromptFragment], step: u32) -> serde_json::Value {
        let mut receipt = self.attempt_manifest(model, request);
        receipt["step"] = serde_json::json!(step);
        receipt["selected_tools"] = serde_json::json!(request.tools.iter().filter_map(|tool| tool.pointer("/function/name").and_then(serde_json::Value::as_str)).collect::<Vec<_>>());
        receipt["fragments"] = serde_json::json!(fragments.iter().map(|fragment| {
            let mut entry = crate::uar::runtime::prompt::ManifestFragment::from(fragment);
            if fragment.id == "retrieved.rag" {
                entry.source = "host.knowledge".into();
            }
            entry
        }).collect::<Vec<_>>());
        receipt["connection_fingerprint"] = serde_json::json!(self.run_model_bindings.as_ref().and_then(|bindings| bindings.routing(model)).map(|binding| &binding.connection_fingerprint));
        receipt
    }

    /// Witness the vetted, projected retrieval block in the final prepared request.
    /// Provider submission and the observer's wire capture are separate signals.
    fn record_prepared_knowledge(&self, manifest: &mut serde_json::Value, request: &LlmRequest,
        fragments: &[crate::uar::runtime::prompt::PromptFragment]) {
        let Some((vetted, _)) = self.provider_knowledge.as_ref().and_then(|k| k.retrieval.as_deref()) else { return };
        let mut projected = vetted.clone();
        self.secret_scrubber.project_fragments(std::slice::from_mut(&mut projected));
        if !projected.content.trim().is_empty() && fragments.contains(&projected)
            && prepared_system_contains(request, &projected.marked_content()) {
            manifest["prepared_knowledge_fragment_hash"] = serde_json::json!(projected.content_hash);
        }
    }

    fn provider_failure(&self, error: &anyhow::Error, streaming: bool) -> NormalizedEvent {
        if let Some((code, message)) = Self::skill_failure(error)
            .or_else(|| super::router::DestinationAdmissionError::count_failure(error))
        {
            return NormalizedEvent::Error { message, code: Some(code.into()) };
        }
        if super::tool_call_identity::is_rejection(error)
            && let Some(rejected) = &self.tool_identity_rejected
        {
            rejected.store(true, std::sync::atomic::Ordering::Release);
        }
        if !self.endpoint_settings_profiles.is_empty() {
            let diagnostic = super::team_failure::diagnostic(error, streaming);
            tracing::warn!(
                code = diagnostic.code.as_str(),
                diagnostic_reference = diagnostic.protected_diagnostic_ref.as_deref(),
                provider_error_kind = super::ProviderError::from_anyhow(error)
                    .map_or("provider_error", super::ProviderError::code),
                source_stage = diagnostic.source_stage.as_deref(),
                category = diagnostic.category.as_deref(),
                http_status = diagnostic.http_status,
                collaboration_code = diagnostic.collaboration_code.as_deref(),
                "Captured safe team provider failure"
            );
            return NormalizedEvent::Error {
                message: super::team_failure::reason(&diagnostic),
                code: Some(diagnostic.code),
            };
        }
        if let Some((code, message)) = crate::uar::runtime::cost_budget::client_failure(error) {
            return NormalizedEvent::Error {
                message,
                code: Some(code.to_owned()),
            };
        }
        NormalizedEvent::Error {
            message: self.secret_scrubber.scrub(&error.to_string()),
            code: Some(
                super::ProviderError::from_anyhow(error)
                    .map_or("provider_error", super::ProviderError::code)
                    .to_owned(),
            ),
        }
    }

    fn provider_log_summary(&self, error: &anyhow::Error) -> String {
        if self.endpoint_settings_profiles.is_empty() {
            self.secret_scrubber.scrub(&error.to_string())
        } else {
            super::ProviderError::from_anyhow(error)
                .map_or("provider_error", super::ProviderError::code)
                .to_owned()
        }
    }

    #[must_use]
    pub fn with_resolved_turn(
        mut self,
        turn: Arc<crate::uar::runtime::turn::ResolvedTurn>,
    ) -> Self {
        self.resolved_turn = Some(turn);
        self
    }

    pub(crate) fn with_client_tool_budget(
        mut self,
        budget: Arc<crate::uar::runtime::cost_budget::ModelCallBudget>,
    ) -> Self {
        self.client_tool_budget = Some(budget);
        self
    }

    pub(crate) fn with_client_graph_state(mut self, state: serde_json::Value) -> Self {
        self.client_graph_state = Some(state);
        self
    }

    /// Persist pre-format tool results through the trusted host's run store.
    #[must_use]
    pub fn with_canonical_receipt_store(
        mut self,
        store: Option<Arc<dyn crate::uar::persistence::PersistenceLayer>>,
    ) -> Self {
        self.canonical_receipt_store = store;
        self
    }

    #[must_use]
    pub fn with_secret_scrubber(
        mut self,
        capture: crate::uar::runtime::turn::host::RunSecretScrubber,
    ) -> Self {
        self.secret_scrubber.extend(capture);
        self
    }

    async fn preserve_canonical_tool_result(
        &self,
        sequence: u64,
        call_id: &str,
        tool: &str,
        source: crate::uar::persistence::agent_threads::CanonicalReceiptSource,
        outcome: ToolOutcome,
        value: serde_json::Value,
        raw_segments: Vec<crate::uar::persistence::agent_threads::CanonicalRawSegment>,
        acquisition_complete: bool,
        observed_bytes: u64,
    ) -> anyhow::Result<serde_json::Value> {
        let projected = self.secret_scrubber.project_receipt(value, raw_segments)?;
        let Some(store) = &self.canonical_receipt_store else {
            return Ok(projected.value);
        };
        let turn = self
            .resolved_turn
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Canonical receipt store has no resolved turn"))?;
        let mut receipt =
            crate::uar::persistence::agent_threads::CanonicalToolReceipt::acquire_with_segments(
                turn.environment().owner_id.clone(),
                turn.environment().run_id.clone(),
                sequence,
                call_id,
                tool,
                source,
                projected.value,
                projected.raw_segments,
                acquisition_complete,
                observed_bytes,
            )?;
        receipt.principal_key = turn
            .verified_owner()
            .and_then(|owner| owner.credential_principal())
            .map(|principal| principal.storage_key());
        receipt.outcome = Some(outcome);
        receipt.secret_projection = Some(projected.secret_projection);
        let stored = store.save_canonical_tool_receipt(&receipt).await?;
        stored.typed_value.ok_or_else(|| {
            anyhow::anyhow!(
                "Canonical tool result was not retained: {:?}",
                stored.completeness
            )
        })
    }

    async fn preserve_terminal_tool_failure(
        &self,
        sequence: u64,
        call_id: &str,
        tool: &str,
        source: crate::uar::persistence::agent_threads::CanonicalReceiptSource,
        error: String,
    ) -> anyhow::Result<String> {
        let value = serde_json::json!({
            "status": "error",
            "tool_call_id": call_id,
            "tool": tool,
            "provenance": {
                "source": source,
                "terminal_state": "failed",
                "observed_by": "trusted_host"
            },
            "message": error,
        });
        let stored = self
            .preserve_canonical_tool_result(
                sequence,
                call_id,
                tool,
                source,
                ToolOutcome::ApplicationFailed,
                value,
                Vec::new(),
                true,
                0,
            )
            .await?;
        serde_json::to_string(&stored).map_err(Into::into)
    }

    async fn preserve_mcp_failure(
        &self,
        sequence: u64,
        call_id: &str,
        tool: &str,
        source: crate::uar::persistence::agent_threads::CanonicalReceiptSource,
        error: &anyhow::Error,
    ) -> anyhow::Result<(String, String, ToolOutcome)> {
        let failure = McpToolFailure::find(error);
        let outcome = failure.map_or(ToolOutcome::TransportFailed, |failure| failure.outcome);
        let value = serde_json::json!({
            "status": "error",
            "outcome": outcome,
            "tool_call_id": call_id,
            "tool": tool,
            "provenance": {
                "source": source,
                "terminal_state": if outcome == ToolOutcome::OutcomeUnknown { "outcome_unknown" } else { "failed" },
                "observed_by": "trusted_host"
            },
            "result": failure.and_then(|failure| failure.result.as_ref()),
            "message": match outcome {
                ToolOutcome::ApplicationFailed => "MCP application failure",
                ToolOutcome::OutcomeUnknown => "MCP response lost after dispatch; reconcile before another attempt",
                _ => "MCP failed before dispatch",
            },
        });
        let stored = self
            .preserve_canonical_tool_result(
                sequence,
                call_id,
                tool,
                source,
                outcome,
                value,
                Vec::new(),
                true,
                0,
            )
            .await?;
        let content = serde_json::to_string(&stored)?;
        Ok((content.clone(), content, outcome))
    }

    fn canonical_source_for(
        tool: &str,
        descriptor: &crate::uar::tools::descriptor::ToolDescriptor,
    ) -> crate::uar::persistence::agent_threads::CanonicalReceiptSource {
        if tool == "terminal_exec" {
            crate::uar::persistence::agent_threads::CanonicalReceiptSource::Terminal
        } else if descriptor.source == crate::uar::tools::descriptor::ToolSource::Mcp {
            crate::uar::persistence::agent_threads::CanonicalReceiptSource::Mcp
        } else {
            crate::uar::persistence::agent_threads::CanonicalReceiptSource::Native
        }
    }

    /// Use the host-prepared projection for all MCP advertisement and execution.
    /// Native implementations remain in their existing governed registries.
    #[must_use]
    pub fn with_mcp_preflight(
        mut self,
        preflight: Arc<crate::mcp::preflight::McpPreflight>,
    ) -> Self {
        self.mcp_preflight = Some(preflight);
        self
    }

    async fn call_mcp_tool(
        &self,
        admitted: &crate::uar::runtime::tool_admission::AdmittedToolInvocation,
    ) -> anyhow::Result<serde_json::Value> {
        let call_id = admitted.prepared.model_tool_call_id.as_str();
        let name = admitted.prepared.provider_tool_name.as_str();
        let arguments = admitted.prepared.validated_arguments.clone();
        if self.mcp.is_native_tool(name) {
            let context = self.native_execution_context(call_id);
            return self.dispatch_tool(admitted, ToolExecutionKind::RuntimeNative,
                self.mcp.call_native_with_context(name, arguments, &context)).await?;
        }
        if let Some(preflight) = &self.mcp_preflight {
            return self.dispatch_tool(admitted, ToolExecutionKind::HostMcp,
                preflight.call_tool(name, arguments, admitted.host_receipt.mcp_request_meta())).await?;
        }
        self.dispatch_tool(admitted, ToolExecutionKind::HostMcp,
            self.mcp.call_namespaced_tool_with_meta(name, arguments, admitted.host_receipt.mcp_request_meta())).await?
    }

    /// Execute a graph's explicit MCP operation at the same trusted boundary
    /// as a model tool call. Graph state supplies arguments, never authority.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_graph_mcp_tool(
        &self,
        run_id: &str,
        step: u32,
        name: &str,
        arguments: serde_json::Value,
        events: &dyn crate::uar::domain::events::RuntimeEventSink,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<String> {
        use crate::uar::domain::events::NormalizedEvent as RuntimeEvent;
        anyhow::ensure!(!cancellation.is_cancelled(), "Graph tool host is closed");
        let turn = self
            .resolved_turn
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Graph tool host has no resolved turn"))?;
        anyhow::ensure!(
            turn.environment().run_id == run_id,
            "Graph tool belongs to another run"
        );
        let mut host = self.clone();
        if let Some(activation) = &self.skill_activation {
            let context = activation.context.lock().await;
            host.mcp = Arc::new(context.mcp().clone());
            host.mcp_preflight = context.mcp_preflight().cloned();
        }
        if let Some(preflight) = &host.mcp_preflight {
            anyhow::ensure!(
                turn.verified_owner() == Some(preflight.owner()),
                "Graph MCP binding belongs to another owner"
            );
        }
        let descriptors = host.assembled_descriptors().await?;
        let descriptor = descriptors
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("Graph tool is absent from the captured projection"))?;
        anyhow::ensure!(
            descriptor.source == crate::uar::tools::descriptor::ToolSource::Mcp
                || host.mcp.is_native_tool(name),
            "Graph tool is not an MCP registry operation"
        );
        anyhow::ensure!(
            !matches!(descriptor.exposure, Exposure::Hidden | Exposure::ModelOnly),
            "Graph tool is not exposed to host callers"
        );
        anyhow::ensure!(
            !host.requires_sandbox(descriptor),
            "Graph MCP operation has no sandbox execution adapter"
        );
        let arguments_json = serde_json::to_string(&arguments)?;
        let arguments = validate::validate(&descriptor.validator, &arguments_json)?;
        let call_id = Uuid::new_v4().to_string();
        anyhow::ensure!(
            host.tool_approval_gate.is_some(),
            "Graph tool host has no approval gate"
        );
        let admitted = host
            .prepare_and_admit_tool(
                call_id.clone(),
                descriptor,
                arguments.clone(),
                step as usize,
            )
            .await
            .map_err(|reason| if reason.is::<KnowledgeBlocked>() || reason.is::<DispatchOutcomeUnknown>() { reason } else { anyhow::anyhow!("Graph tool rejected: {reason}") })?;
        events
            .emit(RuntimeEvent::ToolStart {
                run_id: run_id.to_owned(),
                call_index: step as usize,
                tool_call_id: call_id.clone(),
                tool: name.to_owned(),
                input: arguments.clone(),
            })
            .await;
        // ToolStart publication awaits the event sink. Revocation during that
        // await must not turn shutdown's drain into a new external operation.
        let result = if cancellation.is_cancelled() {
            host.tool_admission
                .cancel(
                    admitted.prepared.as_ref(),
                    &admitted.host_receipt.admission_id,
                    crate::uar::runtime::tool_admission::AdmissionCancellationReason::Cancelled,
                )
                .await?;
            Err(ToolDispatchBlocked("Graph tool cancelled before dispatch").into())
        } else {
            host.call_mcp_tool(&admitted).await
        };
        let result = match result {
            Err(error) if tool_without_execution_receipt(&error) => return Err(error),
            other => other,
        };
        let (canonical_content, execution_outcome) = match result {
            Ok(result) => match host
                .preserve_canonical_tool_result(
                    u64::from(step) << 32,
                    &call_id,
                    name,
                    crate::uar::persistence::agent_threads::CanonicalReceiptSource::Graph,
                    ToolOutcome::Succeeded,
                    result,
                    Vec::new(),
                    true,
                    0,
                )
                .await
            {
                Ok(result) => (serde_json::to_string(&result)?, ToolOutcome::Succeeded),
                Err(error) => (
                    format!("Canonical receipt error: {error}"),
                    ToolOutcome::OutcomeUnknown,
                ),
            },
            Err(error) => {
                let (canonical, _, outcome) = host
                    .preserve_mcp_failure(
                        u64::from(step) << 32,
                        &call_id,
                        name,
                        crate::uar::persistence::agent_threads::CanonicalReceiptSource::Graph,
                        &error,
                    )
                    .await?;
                (canonical, outcome)
            }
        };
        host.tool_admission
            .finish_outcome(&admitted, execution_outcome.into())
            .await
            .map_err(|error| {
                anyhow::anyhow!("Graph tool terminal receipt was not persisted: {error}")
            })?;
        let display_content = crate::uar::runtime::context::truncate::formatted_truncate_for_model(
            &canonical_content,
            descriptor.output_limit.unwrap_or(host.tool_output_policy),
            &host.llm_config.model,
        );
        events
            .emit(RuntimeEvent::ToolEnd {
                run_id: run_id.to_owned(),
                call_index: step as usize,
                tool_call_id: call_id,
                tool: name.to_owned(),
                output: serde_json::Value::String(display_content.clone()),
                ok: execution_outcome.succeeded(),
            })
            .await;
        anyhow::ensure!(execution_outcome.succeeded(), "{display_content}");
        Ok(canonical_content)
    }

    #[must_use]
    pub fn with_shadow_turn(
        mut self,
        turn: Arc<crate::uar::runtime::turn::ResolvedTurn>,
        history: Vec<Message>,
    ) -> Self {
        self.shadow_turn = Some((turn, history));
        self
    }

    /// Attach the host-owned world state for reduction and governed file reads.
    pub fn with_world_state(
        mut self,
        state: Arc<crate::uar::runtime::world_state::runtime::WorldStateRuntime>,
    ) -> Self {
        self.world_state = Some(state);
        self
    }

    fn native_execution_context(
        &self,
        call_id: &str,
    ) -> crate::uar::runtime::native_skill::NativeExecutionContext {
        crate::uar::runtime::native_skill::NativeExecutionContext {
            presentations: self
                .resolved_turn
                .as_ref()
                .and_then(|turn| turn.presentations().cloned())
                .map(|snapshot| {
                    crate::uar::runtime::native_skill::PresentationExecutionContext::new(
                        snapshot, call_id,
                    )
                }),
            verified_owner: self
                .resolved_turn
                .as_ref()
                .and_then(|turn| turn.verified_owner().cloned()),
            session_id: self
                .resolved_turn
                .as_ref()
                .map(|turn| turn.environment().session_id.clone()),
            thread_policy: self.thread_policy.clone(),
            terminal_scope: self.terminal_scope.clone(),
            artifact_collector: self.artifact_collector.clone(),
            project_instructions: self
                .world_state
                .as_ref()
                .map(|state| Arc::clone(&state.instructions)),
        }
    }

    async fn assembled_descriptors(&self) -> anyhow::Result<BTreeMap<String, Arc<ToolDescriptor>>> {
        let mut descriptors = BTreeMap::<String, Arc<ToolDescriptor>>::new();
        let mut mcp_descriptors = self.mcp.descriptors();
        if let Some(preflight) = &self.mcp_preflight {
            mcp_descriptors
                .retain(|tool| tool.source != crate::uar::tools::descriptor::ToolSource::Mcp);
            let current_servers = preflight.current_server_names();
            mcp_descriptors.extend(
                preflight
                    .projection()
                    .tools()
                    .values()
                    .filter(|tool| current_servers.contains(tool.server().name()))
                    .map(|tool| Arc::clone(tool.descriptor())),
            );
        }
        for descriptor in mcp_descriptors
            .into_iter()
            .chain(self.native_skills.descriptors().await)
        {
            if let Some(existing) = descriptors.get(&descriptor.provider_name) {
                if !existing.equivalent_to(&descriptor) {
                    return Err(ToolCollision {
                        provider_name: descriptor.provider_name.clone(),
                    }
                    .into());
                }
            } else {
                descriptors.insert(descriptor.provider_name.clone(), descriptor);
            }
        }
        Ok(descriptors)
    }

    /// Attach one fallback driver and failover configuration.
    ///
    /// When `failover_config.enabled` is `true` and the primary driver fails,
    /// the orchestrator will re-try the same request against the fallback.
    /// This compatibility helper uses the first configured fallback model.
    #[must_use]
    pub fn with_failover(
        self,
        fallback_driver: Arc<dyn LlmDriver>,
        failover_config: FailoverConfig,
    ) -> Self {
        let model = failover_config.fallback_models.first().map_or_else(
            || "external/fallback".to_string(),
            |fallback| fallback.model.clone(),
        );
        self.with_failovers(vec![(model, fallback_driver)], failover_config)
    }

    /// Attach an ordered set of fallback model drivers.
    #[must_use]
    pub fn with_failovers(
        mut self,
        fallback_drivers: Vec<(String, Arc<dyn LlmDriver>)>,
        failover_config: FailoverConfig,
    ) -> Self {
        self.fallback_drivers = fallback_drivers
            .into_iter()
            .map(|(model, driver)| FailoverTarget {
                provider_id: super::registry::split_model_string_pub(&model).0,
                model,
                driver,
            })
            .collect();
        self.failover_config = failover_config;
        self
    }

    /// Attach the shared provider-health monitor (CH-03). Driver
    /// successes/failures are recorded against it so `ModelRouter` and
    /// `ProviderRegistry::resolve_to_llm_config` see the outcome on the very
    /// next call.
    #[must_use]
    pub fn with_health_monitor(
        mut self,
        health_monitor: Arc<super::health::ProviderHealthMonitor>,
    ) -> Self {
        self.health_monitor = Some(health_monitor);
        self
    }

    /// Build a driver for one `FailoverConfig::fallback_models` entry, reusing
    /// `base_llm_config` for every field except `model`/`api_key`/`base_url`
    /// (CH-03). Used by callers wiring `with_failover` from app config.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying LLM client cannot be constructed.
    pub fn build_fallback_driver(
        base_llm_config: &LlmConfig,
        fallback: &FallbackModel,
    ) -> anyhow::Result<Arc<dyn LlmDriver>> {
        let fallback_llm_config = Self::fallback_llm_config(base_llm_config, fallback);
        build_driver(&fallback_llm_config)
    }

    pub(crate) fn fallback_llm_config(base: &LlmConfig, fallback: &FallbackModel) -> LlmConfig {
        let mut config = base.clone();
        config.model.clone_from(&fallback.model);
        config.resolved_provider_id = None;
        config.resolved_model_id = None;
        config.api_key.clone_from(&fallback.api_key);
        config.base_url.clone_from(&fallback.base_url);
        config
    }

    /// Get the LLM configuration.
    #[must_use]
    #[allow(dead_code)]
    pub fn llm_config(&self) -> &LlmConfig {
        &self.llm_config
    }

    /// Get the MCP registry.
    #[must_use]
    #[allow(dead_code)]
    pub fn mcp(&self) -> &McpRegistry {
        &self.mcp
    }

    pub(crate) fn with_tool_offer_policy(mut self, policy: ToolOfferPolicy) -> Self {
        self.tool_offer_policy = policy;
        self
    }

    async fn offered_descriptors(&self) -> anyhow::Result<BTreeMap<String, Arc<ToolDescriptor>>> {
        Ok(self
            .tool_offer_policy
            .filter(self.assembled_descriptors().await?)
            .await)
    }

    /// Set a tool approval gate that will be consulted before each tool call.
    #[must_use]
    pub fn with_tool_approval_gate(mut self, gate: ToolApprovalGate) -> Self {
        self.tool_approval_gate = Some(gate);
        self
    }

    /// Attach the run's host-bound exact-invocation admission service.
    #[must_use]
    pub fn with_tool_admission(
        mut self,
        admission: Arc<crate::uar::runtime::tool_admission::ToolAdmissionRuntime>,
    ) -> Self {
        self.tool_admission = admission;
        self
    }

    /// Observer for the separately compiled acceptance sidecar's finalizer.
    #[cfg(feature = "bauar-native-admission-gate")]
    pub(crate) fn native_admission_gate(
        &self,
    ) -> Arc<crate::uar::runtime::native_skills::search_tools_gate::NativeAdmissionGateObserver>
    {
        Arc::clone(&self.native_admission_gate)
    }

    /// Attach a sandbox runner and execution mode for tool isolation.
    ///
    /// Sandboxed mode requires isolation for every tool; Auto requires it for
    /// code-execution tools. A descriptor's sandbox requirement always applies.
    /// Missing isolation or an unsupported tool adapter returns a failed result
    /// and never falls through to direct native/MCP execution.
    #[must_use]
    pub fn with_sandbox(
        mut self,
        runner: Arc<dyn crate::sandbox::SandboxRunner>,
        mode: crate::uar::domain::artifact::ToolExecutionMode,
    ) -> Self {
        self.sandbox_runner = Some(runner);
        self.tool_execution_mode = mode;
        self
    }

    /// Apply the artifact's execution mode even when no sandbox is available.
    /// Absence of a runner is not permission to discard an isolation policy.
    #[must_use]
    pub fn with_tool_execution_mode(
        mut self,
        mode: crate::uar::domain::artifact::ToolExecutionMode,
    ) -> Self {
        self.tool_execution_mode = mode;
        self
    }

    /// Bind the host-owned operation scope. The host must retain its lease and
    /// drain it before terminal completion; an unowned runner cannot execute.
    #[must_use]
    pub fn with_sandbox_scope(mut self, scope: crate::sandbox::execution::SandboxRun) -> Self {
        self.sandbox_scope = Some(scope);
        self
    }

    /// Attach the trusted host's terminal lifetime scope after run admission.
    pub(crate) fn with_terminal_scope(
        mut self,
        scope: crate::uar::tools::terminal_process::TerminalRun,
    ) -> Self {
        self.terminal_scope = Some(scope);
        self
    }

    /// Retain the exact actor invocation's structured-output receipt.
    pub(crate) fn with_artifact_collector(
        mut self,
        collector: Option<crate::uar::runtime::thread::artifacts::RunArtifactCollector>,
    ) -> Self {
        self.artifact_collector = collector;
        self
    }

    /// Retain the host-intersected authority for direct native tool calls.
    pub(crate) fn with_thread_policy(
        mut self,
        policy: Arc<crate::uar::runtime::thread::policy_intersection::ThreadPolicy>,
    ) -> Self {
        self.thread_policy = Some(policy);
        self
    }

    fn requires_sandbox(&self, descriptor: &crate::uar::tools::descriptor::ToolDescriptor) -> bool {
        use crate::uar::domain::artifact::ToolExecutionMode;
        descriptor.sandbox_required
            || match self.tool_execution_mode {
                ToolExecutionMode::Direct => false,
                ToolExecutionMode::Sandboxed => true,
                ToolExecutionMode::Auto => descriptor.effect == ToolEffect::CodeExecution,
            }
    }

    /// Apply bounded provider retry and stream-start policy to this run.
    #[must_use]
    pub fn with_resilience_policy(
        mut self,
        policy: crate::uar::settings::resilience_policy::ResiliencePolicy,
    ) -> Self {
        self.resilience_policy = policy;
        self
    }

    /// Set the bound applied to every recorded tool result.
    #[must_use]
    pub fn with_tool_output_policy(
        mut self,
        policy: crate::uar::runtime::context::truncate::TruncationPolicy,
    ) -> Self {
        self.tool_output_policy = policy;
        self
    }

    /// The host projects the final assessed text; private tool-round prose is not a public continuation.
    pub(crate) fn with_deferred_knowledge_answer(mut self, enabled: bool) -> Self {
        self.defer_knowledge_answer = enabled;
        self
    }

    #[must_use]
    pub(crate) fn with_provider_knowledge(mut self, knowledge: Option<ProviderKnowledge>) -> Self {
        self.provider_knowledge = knowledge.map(|binding| binding.with_open_timeout(
            std::time::Duration::from_millis(self.resilience_policy.stream_start_timeout_ms)));
        self
    }

    pub(crate) fn with_prefix_cache(mut self, cache: Option<crate::uar::prompt_cache::PreparedPrefixCache>) -> Self {
        self.prefix_cache = cache;
        self
    }

    #[must_use]
    pub fn with_cache_strategy(mut self, strategy: Option<CacheStrategy>) -> Self {
        self.cache_strategy = strategy;
        self
    }

    /// Start a chat interaction with the given user message.
    ///
    /// Returns a stream of [`NormalizedEvent`]s that includes:
    /// - `StreamStart` with a unique request ID
    /// - `MessageDelta` for assistant text
    /// - `ToolCallDelta` and `ToolCallComplete` for tool calls
    /// - `ToolResult` after tool execution
    /// - `Done` when complete
    ///
    /// The orchestrator will automatically execute tool calls and feed
    /// results back to the LLM until a final response is produced.
    #[allow(dead_code)]
    pub async fn chat(
        &self,
        user_message: &str,
    ) -> anyhow::Result<impl Stream<Item = NormalizedEvent> + Send> {
        self.chat_with_history(vec![Message {
            role: MessageRole::User,
            content: MessageContent::text(user_message),
            tool_call_id: None,
            tool_calls: None,
        }])
        .await
    }

    /// Start a chat interaction with existing message history.
    pub(crate) async fn graph_chat_with_history(
        &self,
        run_id: &str,
        messages: Vec<Message>,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<impl Stream<Item = NormalizedEvent> + Send + 'static> {
        anyhow::ensure!(
            self.resolved_turn
                .as_ref()
                .is_some_and(|turn| { turn.environment().run_id == run_id }),
            "Graph model turn belongs to another run"
        );
        anyhow::ensure!(
            !cancellation.is_cancelled(),
            "Graph model turn is cancelled"
        );
        let gate = self
            .tool_approval_gate
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Graph model turn has no host approval gate"))?;
        let cancellation = cancellation.clone();
        let mut host = self.clone();
        host.tool_approval_gate = Some(Arc::new(move |invocation| {
            let gate = Arc::clone(&gate);
            let cancellation = cancellation.clone();
            Box::pin(async move {
                if cancellation.is_cancelled() {
                    return ToolApprovalResult::Cancelled {
                        reason: "Graph model turn is cancelled".into(),
                    };
                }
                let decision = gate(invocation).await;
                if cancellation.is_cancelled() {
                    ToolApprovalResult::Cancelled {
                        reason: "Graph model turn is cancelled".into(),
                    }
                } else {
                    decision
                }
            })
        }));
        host.chat_with_history_mode(messages, true).await
    }

    /// Start a chat interaction with existing message history.
    pub async fn chat_with_history(
        &self,
        messages: Vec<Message>,
    ) -> anyhow::Result<impl Stream<Item = NormalizedEvent> + Send + 'static + use<>> {
        self.chat_with_history_mode(messages, false).await
    }

    /// Captured graph capabilities cannot enter the legacy ungoverned remote
    /// adapter. This is not an authorization handshake with an A2A peer.
    pub(crate) fn check_graph_remote_compatibility(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.mcp_preflight.is_none() && self.thread_policy.is_none(),
            "Captured or delegated graph runs require a policy-bound remote delegation host"
        );
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn chat_with_history_mode(
        &self,
        messages: Vec<Message>,
        require_terminal: bool,
    ) -> anyhow::Result<impl Stream<Item = NormalizedEvent> + Send + 'static + use<>> {
        let request_id = Uuid::new_v4().to_string();
        let exposure = crate::mcp::exposure::McpToolExposure::default();
        let initial_exposure = exposure.project(&self.offered_descriptors().await?);
        let offer_search =
            initial_exposure.has_deferred() && self.tool_offer_policy.allows_search().await;

        tracing::info!(
            request_id = %request_id,
            message_count = messages.len(),
            tool_count = initial_exposure.visible().len() + usize::from(offer_search),
            "Starting orchestrator chat"
        );

        // Log initial message history
        for (idx, msg) in messages.iter().enumerate() {
            let content_preview = msg.content.as_text().map_or(0, str::len);
            tracing::debug!(
                request_id = %request_id,
                message_index = idx,
                role = ?msg.role,
                content_length = content_preview,
                has_tool_calls = msg.tool_calls.is_some(),
                "Initial message"
            );
        }

        let mut orchestrator = self.clone();
        // Discovery controls and selections belong to this stream, never the
        // shared host registry or another child using the same native handlers.
        orchestrator.native_skills = Arc::new(self.native_skills.filtered(None).await);
        let mut messages = messages.clone();
        for message in &mut messages {
            orchestrator.secret_scrubber.project_message(message);
        }
        if let Some(history) = &mut orchestrator.canonical_history {
            for message in history {
                orchestrator.secret_scrubber.project_message(message);
            }
        }
        if let Some(fragments) = &mut orchestrator.canonical_fragments {
            orchestrator.secret_scrubber.project_fragments(fragments);
        }
        let output_capture = orchestrator.secret_scrubber.clone();

        let stream = async_stream::stream! {
            // Emit stream start
            yield NormalizedEvent::StreamStart {
                request_id: request_id.clone(),
            };

            // Convert messages to JSON for the driver
            let mut message_json: Vec<serde_json::Value> = messages
                .iter()
                .map(|m| serde_json::to_value(m).unwrap_or_default())
                .collect();
            let canonical_messages = if require_terminal && orchestrator.governed_history.is_none() {
                &messages
            } else {
                orchestrator.canonical_history.as_ref().unwrap_or(&messages)
            };
            let mut caller_visible_assistant_text = String::new();
            let mut canonical_message_json: Vec<serde_json::Value> = canonical_messages
                .iter()
                .map(|message| serde_json::to_value(message).unwrap_or_default())
                .collect();

            tracing::debug!(
                request_id = %request_id,
                "Converted messages to JSON for driver"
            );

            let mut iteration = 0;
            let mut search_registered = false;

            'turn_steps: loop {
                if iteration >= MAX_TOOL_ITERATIONS {
                    tracing::error!(
                        request_id = %request_id,
                        iteration = iteration,
                        max_iterations = MAX_TOOL_ITERATIONS,
                        "Maximum tool loop iterations exceeded"
                    );
                    yield NormalizedEvent::Error {
                        message: "Maximum tool loop iterations exceeded".to_string(),
                        code: Some("MAX_ITERATIONS".to_string()),
                    };
                    break;
                }
                iteration += 1;
                let step = u32::try_from(iteration).unwrap_or(u32::MAX);

                let mut reduced_skill_history = None;
                let mut request_messages = message_json.clone();
                let mut active_bodies = Vec::new();
                let mut step_fragments = orchestrator.canonical_fragments.as_deref()
                    .or_else(|| orchestrator.resolved_turn.as_ref().map(|turn| turn.fragments()))
                    .map(|fragments| {
                    fragments.iter().filter(|fragment| {
                        fragment.retention != crate::uar::runtime::prompt::Retention::Reclaimable
                            && (iteration == 1 || fragment.section != crate::uar::runtime::prompt::PromptSection::WorldState)
                    }).cloned().collect::<Vec<_>>()
                }).unwrap_or_default();
                let mut skill_usage = crate::uar::runtime::skills::usage::SkillRequestUsage::new(
                    orchestrator.llm_config.model.clone(), Vec::new(), orchestrator.llm_config.cost_tracking,
                );
                if let Err(error) = orchestrator.require_current_skills(None).await {
                    yield orchestrator.provider_failure(&error, false);
                    break;
                }
                let mut active_skills = Vec::new();
                if let Some(activation) = &orchestrator.skill_activation {
                    let (mcp, preflight, active) = {
                        let context = activation.context.lock().await;
                        (context.mcp().clone(), context.mcp_preflight().cloned(), context.active())
                    };
                    skill_usage.skills = active.iter().map(|entry| entry.skill.skill_id.clone()).collect();
                    active_bodies = active.iter().map(|entry| entry.fragment()).collect();
                    orchestrator.mcp = Arc::new(mcp);
                    if let Some(preflight) = preflight { orchestrator.mcp_preflight = Some(preflight); }
                    active_skills = active;
                }

                // The request's tool list is projected before history is reduced so
                // that reduction and refusal use the tools actually sent this step.
                let projected = async {
                    use crate::uar::runtime::native_skills::search_tools::{SEARCH_TOOLS_NAME, SearchToolsTool};
                    let mut current = orchestrator.assembled_descriptors().await?;
                    if search_registered { current.remove(SEARCH_TOOLS_NAME); }
                    // A denied host name cannot become caller-owned through offer filtering.
                    if let Some(client) = orchestrator.resolved_turn.as_ref()
                        .and_then(|turn| turn.client_tools())
                        .filter(|client| !client.tools.is_empty())
                    {
                        let namespace = exposure.preview(&current);
                        let collision = namespace.visible().keys().map(String::as_str)
                            .chain(namespace.has_deferred().then_some(SEARCH_TOOLS_NAME))
                            .find(|name| client.owns(name));
                        if let Some(name) = collision {
                            return Err(crate::uar::runtime::turn::contributors::AssemblyError::ToolChanged {
                                name: name.to_owned(),
                            }.into());
                        }
                    }
                    let current = orchestrator.tool_offer_policy.filter(current).await;
                    let snapshot = exposure.project_with_preflight(&current, orchestrator.mcp_preflight.clone());
                    let mut visible = snapshot.visible().clone();
                    if snapshot.has_deferred() && orchestrator.tool_offer_policy.allows_search().await {
                        if !search_registered {
                            if current.contains_key(SEARCH_TOOLS_NAME) {
                                return Err(ToolCollision { provider_name: SEARCH_TOOLS_NAME.to_owned() }.into());
                            }
                            let search = SearchToolsTool::new(exposure.clone())
                                .with_thread_policy(orchestrator.thread_policy.clone());
                            #[cfg(feature = "bauar-native-admission-gate")]
                            let search = search.with_gate_observer(Arc::clone(&orchestrator.native_admission_gate));
                            orchestrator.native_skills.register(search).await?;
                            search_registered = true;
                        }
                        let descriptor = orchestrator.native_skills.descriptor(SEARCH_TOOLS_NAME).await
                            .ok_or_else(|| anyhow::anyhow!("registered MCP discovery control is missing"))?;
                        visible.insert(SEARCH_TOOLS_NAME.to_owned(), descriptor);
                    }
                    Ok::<_, anyhow::Error>(visible)
                }.await;
                let mut descriptors = match projected {
                    Ok(visible) => Arc::new(visible),
                    Err(error) => {
                        yield NormalizedEvent::Error {
                            message: error.to_string(),
                            code: Some(if error.is::<crate::uar::runtime::turn::contributors::AssemblyError>() {
                                "TURN_ASSEMBLY_REJECTED"
                            } else {
                                "TOOL_ASSEMBLY_FAILED"
                            }.to_string()),
                        };
                        break;
                    }
                };
                // Execution consults this same frozen visible map, so a search
                // cannot authorize another call in the current model batch.
                let tools = descriptors.values().map(|tool| tool.openai_tool_json()).collect::<Vec<_>>();

                if let Some(activation) = &orchestrator.skill_activation {
                    let destination_contract = orchestrator.destination_preparations.as_ref()
                        .and_then(|preparations| preparations.budget_contract(&orchestrator.primary_destination))
                        .or(orchestrator.request_budget_contract.as_ref());
                    let input_allowance = match destination_contract {
                        Some(contract) => crate::uar::runtime::context::budget::input_allowance_for_limits(&contract.limits)
                            .ok().and_then(|allowance| usize::try_from(allowance).ok()).unwrap_or(0),
                        None => activation.context_limit.saturating_sub(
                            crate::uar::runtime::context::reduce::RESPONSE_RESERVE_TOKENS),
                    };
                    let active = active_skills;
                    // The window carries no tool cost; this step's actual tool
                    // definitions are withheld here, on every iteration.
                    let tool_tokens = crate::uar::runtime::context::reduce::tool_definition_tokens(&activation.model, &tools);
                    let history = match serde_json::from_value::<Vec<Message>>(serde_json::Value::Array(message_json.clone())) {
                        Ok(history) => history,
                        Err(error) => {
                            yield NormalizedEvent::Error {
                                message: error.to_string(),
                                code: Some("HISTORY_NORMALIZATION_FAILED".to_string()),
                            };
                            break;
                        }
                    };
                    // Initial history was already reduced by the run manager.
                    // Later steps reduce body-free history before reattachment.
                    let world_contributor = if iteration > 1 {
                        match &orchestrator.world_state {
                            Some(world_state) => Some(world_state.prepared_contributor(false).await),
                            None => None,
                        }
                    } else { None };
                    let world_reserved_tokens = if let Some(contributor) = &world_contributor {
                        match contributor.reserved_tokens(&history, &activation.model) {
                            Ok(tokens) if tokens < input_allowance => tokens,
                            result => {
                                let message = match result {
                                    Ok(tokens) => format!("World state requires {tokens} tokens and does not fit the model context budget"),
                                    Err(error) => error.to_string(),
                                };
                                yield NormalizedEvent::Error { message, code: Some("WORLD_STATE_BUDGET_EXCEEDED".into()) };
                                break;
                            }
                        }
                    } else { 0 };
                    // Refuse before any provider call when this step's tools, world
                    // state and the response reserve already fill the window.
                    let history_limit = match crate::uar::runtime::context::reduce::reserve_fixed_input_tokens(
                        input_allowance, world_reserved_tokens, tool_tokens,
                    ) {
                        Ok(limit) => limit,
                        Err(error) => {
                            // New refusals use the lowercase code the run manager emits for
                            // the same condition; no layer between here and the client
                            // normalizes case.
                            yield NormalizedEvent::Error {
                                message: error.to_string(),
                                code: Some(error.code().to_string()),
                            };
                            break;
                        }
                    };
                    let (mut history, rewritten) = if iteration > 1 && orchestrator.governed_history.is_none() {
                        let reduction = if !active.is_empty() && let Some((summary, allowance)) = &activation.summary {
                            let spans = crate::uar::runtime::context::reduce::canonical_prose_spans(&history);
                            crate::uar::runtime::context::reduce::reduce_history_with_input_allowance_and_auxiliary(
                                history, &activation.strategy, &activation.model, history_limit,
                                Some(summary.as_ref()), Some(allowance), &spans,
                            ).await
                        } else {
                            crate::uar::runtime::context::reduce::reduce_history_with_input_allowance(
                                history, &activation.strategy, &activation.model,
                                history_limit, Some(orchestrator.driver.as_ref()), destination_contract, &[],
                            ).await
                        };
                        match reduction {
                            Ok((history, report)) => (history, report.history_rewritten),
                            Err(error) => {
                                yield NormalizedEvent::Error {
                                    message: crate::uar::runtime::context::reduce::liability_message(
                                        &error, world_reserved_tokens.saturating_add(tool_tokens),
                                    ),
                                    code: Some(error.code().to_ascii_uppercase()),
                                };
                                break;
                            }
                        }
                    } else {
                        (history, false)
                    };
                    if let (Some(world_state), Some(contributor)) = (&orchestrator.world_state, &world_contributor) {
                        match contributor.baseline.prepare(&contributor.snapshot, &history, rewritten) {
                            Ok(update) => {
                                if orchestrator.governed_history.is_some() {
                                    canonical_message_json.extend(update.messages.iter().map(|message| serde_json::json!(message)));
                                }
                                history.extend(update.messages.iter().cloned());
                                step_fragments.extend(update.fragments.iter().cloned());
                                world_state.commit_prepared(&update).await;
                            }
                            Err(error) => {
                                yield NormalizedEvent::Error {
                                    message: error.to_string(), code: Some("WORLD_STATE_ASSEMBLY_FAILED".into()),
                                };
                                break;
                            }
                        }
                    }
                    let dialect = super::prompt_dialect::PromptDialect::detect(&orchestrator.llm_config.model);
                    let attachment = crate::uar::runtime::skills::retention::reattach_skills(
                        &history, &active, &activation.model, activation.context_limit.saturating_sub(tool_tokens),
                        activation.budget,
                        crate::uar::runtime::prompt::RenderOptions {
                            prefers_xml_envelope: dialect.prefers_xml_envelope(),
                            markdown_averse: dialect.markdown_averse(),
                        },
                    );
                    let (attached, skill_fragments) = match attachment {
                        Ok(result) => result,
                        Err(error) => {
                            yield NormalizedEvent::Error {
                                message: error.to_string(), code: Some("skill_budget_overflow".into()),
                            };
                            break;
                        }
                    };
                    step_fragments.extend(skill_fragments);
                    {
                        // Recount every prepared step, including actual tool definitions
                        // and reattached skills; trimming estimates are not fit proof.
                        let measured = crate::uar::runtime::context::token_service::TokenService::count_messages(
                            &activation.model, &attached,
                        );
                        let required_tokens = measured.saturating_add(tool_tokens);
                        if required_tokens > input_allowance {
                            let error = crate::uar::runtime::context::reduce::ReduceHistoryError::ContextOverflow {
                                required_tokens, input_allowance,
                            };
                            yield NormalizedEvent::Error {
                                message: format!(
                                    "{error}; the request holds {measured} estimated message tokens and {tool_tokens} estimated tool-definition tokens against the applicable input allowance {input_allowance}",
                                ),
                                code: Some(error.code().to_string()),
                            };
                            break;
                        }
                    }
                    message_json = history.iter().map(|message| serde_json::json!(message)).collect();
                    if !active.is_empty() && orchestrator.governed_history.is_none() {
                        // Exact destination rendering must consume the reduced
                        // history, including summaries, without its skill projection.
                        reduced_skill_history = Some(message_json.clone());
                    }
                    request_messages = attached.iter().map(|message| serde_json::json!(message)).collect();
                }

                let projection_history = reduced_skill_history.as_deref().unwrap_or(&canonical_message_json);
                // Per-step run progress: this iteration is beginning.
                yield NormalizedEvent::RuntimeStep {
                    step,
                    kind: RuntimeStepKind::Started,
                };

                tracing::info!(
                    request_id = %request_id,
                    iteration = iteration,
                    message_count = message_json.len(),
                    "Starting tool loop iteration"
                );

                let normalize_report = match crate::uar::runtime::context::normalize::normalize_provider_messages(&mut request_messages) {
                    Ok(report) => report,
                    Err(error) => {
                        tracing::error!(
                            request_id = %request_id,
                            iteration,
                            error = %error,
                            "Provider history normalization failed"
                        );
                        yield NormalizedEvent::Error {
                            message: error.to_string(),
                            code: Some("INVALID_HISTORY".to_string()),
                        };
                        break;
                    }
                };
                let _ = normalize_report;

                // CH-04: per-model dialect params (extended-thinking budgets,
                // reasoning-persistence toggles) keyed off the model id.
                // `thinking_budget` doubles as the "this deployment wants
                // reasoning" signal — it was otherwise a dead config knob.
                // A host-supplied OpenAI-compatible gateway owns translation to
                // the underlying provider. Its public request schema need not
                // accept provider-specific fields such as Kimi's `thinking`.
                let dialect_params = Self::dialect_parameters(&orchestrator.llm_config,
                    orchestrator.llm_config.reasoning_effort, orchestrator.llm_config.thinking_budget, message_json.len() > 1);
                let base_req = LlmRequest {
                    messages: request_messages,
                    tools: tools.clone(),
                    output_token_cap: orchestrator.run_model_bindings.as_ref().and_then(|bindings| bindings.initial_ranking.as_ref())
                        .and_then(|ranking| ranking.chosen.get().and(orchestrator.request_budget_contract.as_ref()))
                        .and_then(|contract| u32::try_from(contract.limits.output_tokens).ok())
                        .or_else(|| orchestrator.resolved_turn.as_ref().and_then(|turn| turn.output_token_cap())),
                    tool_choice: orchestrator.resolved_turn.as_ref().and_then(|turn| turn.client_tools()).and_then(|input| input.tool_choice.clone()),
                    parallel_tool_calls: orchestrator.resolved_turn.as_ref().and_then(|turn| turn.client_tools()).and_then(|input| input.parallel_tool_calls),
                    cache_strategy: orchestrator.cache_strategy.clone(),
                    thinking_config: None,
                    anthropic_system: None,
                    extra_params: dialect_params,
                    budget_contract: orchestrator.request_budget_contract.clone(),
                };
                let primary_model = orchestrator.primary_destination.clone();
                let selecting_root = iteration == 1 && orchestrator.run_model_bindings.as_ref().is_some_and(|bindings| bindings.initial_ranking.is_some());
                let mut exact_selected = (!selecting_root).then(|| orchestrator.model_usage.selected(
                    orchestrator.prepared_attempt_context(&primary_model, &base_req, &step_fragments, step), "primary"));
                let prepared = if selecting_root {
                    Ok((base_req.clone(), None))
                } else { orchestrator.prepare_user_attempt(
                    &primary_model,
                    base_req.clone(),
                    projection_history,
                    &step_fragments,
                ).await };
                let (req, mut exact_lookup) = match prepared {
                    Ok(packet) => packet,
                    Err(error) => {
                        if let Some(attempt) = &exact_selected { attempt.refused(); }
                        let (code, message) = Self::skill_failure(&error).unwrap_or_else(|| ("DESTINATION_PREPARATION_FAILED", error.to_string()));
                        yield NormalizedEvent::Error { message, code: Some(code.into()) };
                        break;
                    }
                };

                if let Err(error) = orchestrator.require_current_skills(Some(&step_fragments)).await {
                    yield orchestrator.provider_failure(&error, false);
                    break;
                }
                orchestrator.secret_scrubber.project_fragments(&mut step_fragments);
                let resolved_step = if let Some(turn) = &orchestrator.resolved_turn {
                    let rendered = req.messages.iter().filter_map(|message| message["content"].as_str())
                        .collect::<Vec<_>>().join("\n");
                    let mut budgets = crate::uar::runtime::prompt::PromptBudgets::for_rendered(&rendered);
                    budgets.context_window_tokens = orchestrator.skill_activation.as_ref().map(|activation| activation.context_limit);
                    match crate::uar::runtime::turn::ResolvedStep::new(
                        Arc::clone(turn), step, req.clone(), (*descriptors).clone(),
                        Arc::clone(&orchestrator.mcp), skill_usage.skills.clone(), budgets,
                        step_fragments.clone(),
                    ).and_then(|snapshot| match &orchestrator.mcp_preflight {
                        Some(preflight) => snapshot.with_mcp_preflight(Arc::clone(preflight)),
                        None => Ok(snapshot),
                    }) {
                        Ok(snapshot) => Some(snapshot),
                        Err(error) => {
                            if let Some(attempt) = &exact_selected { attempt.refused(); }
                            yield NormalizedEvent::Error { message: error.to_string(), code: Some("TURN_ASSEMBLY_REJECTED".to_string()) };
                            break;
                        }
                    }
                } else { None };
                let resolved_step = if let (Some(snapshot), Some((typed_turn, initial_history))) = (resolved_step.as_ref(), &orchestrator.shadow_turn) {
                    let comparison = (|| -> anyhow::Result<_> {
                        let history = if iteration == 1 {
                            initial_history.clone()
                        } else {
                            serde_json::from_value::<Vec<Message>>(serde_json::Value::Array(message_json.clone()))?
                        };
                        let dialect = super::prompt_dialect::PromptDialect::detect(&orchestrator.llm_config.model);
                        crate::uar::runtime::turn::shadow::compare_step(
                            snapshot, typed_turn, &history, &active_bodies,
                            orchestrator.skill_activation.as_ref().map(|activation| activation.budget).unwrap_or_default(),
                            crate::uar::runtime::prompt::RenderOptions {
                                prefers_xml_envelope: dialect.prefers_xml_envelope(),
                                markdown_averse: dialect.markdown_averse(),
                            },
                        )
                    })();
                    match comparison {
                        Ok(report) => Some(snapshot.clone().with_shadow(report)),
                        Err(error) => {
                            if let Some(attempt) = &exact_selected { attempt.refused(); }
                            yield NormalizedEvent::Error { message: error.to_string(), code: Some("SHADOW_ASSEMBLY_FAILED".into()) };
                            break;
                        }
                    }
                } else { resolved_step };
                let req = if let Some(snapshot) = &resolved_step {
                    descriptors = Arc::new(snapshot.tools().clone());
                    orchestrator.mcp = Arc::clone(snapshot.mcp());
                    orchestrator.mcp_preflight = snapshot.mcp_preflight().cloned();
                    snapshot.request().clone()
                } else { req };
                let mut attempt_source = base_req;
                attempt_source.tools.clone_from(&req.tools);
                attempt_source.tool_choice.clone_from(&req.tool_choice);
                attempt_source.parallel_tool_calls = req.parallel_tool_calls;
                let mut excluded_roots = std::collections::BTreeSet::new();
                let mut previous_refusal = None;
                let driver_stream = 'root_open: loop {
                let mut initial_packet = if iteration == 1 {
                    match orchestrator.select_prepared_root(&attempt_source, projection_history, &step_fragments, &excluded_roots, previous_refusal.take()).await {
                        Ok(packet) => packet,
                        Err(error) => {
                            if let Some(attempt) = &exact_selected { attempt.refused(); }
                            let (code, message) = Self::skill_failure(&error)
                                .or_else(|| super::router::DestinationAdmissionError::count_failure(&error))
                                .or_else(|| crate::uar::runtime::cost_budget::client_failure(&error))
                                .unwrap_or_else(|| ("destination_preparation_failed", orchestrator.secret_scrubber.scrub(&error.to_string())));
                            yield NormalizedEvent::Error { message, code: Some(code.into()) };
                            break 'turn_steps;
                        }
                    }
                } else { None };
                if initial_packet.is_none() && exact_selected.is_some() {
                    initial_packet = Some((req.clone(), exact_lookup.take()));
                }
                let primary_model = orchestrator.primary_destination.clone();
                if let Some((packet, _)) = &initial_packet {
                    attempt_source.output_token_cap = packet.output_token_cap;
                    attempt_source.extra_params = Self::dialect_parameters(&orchestrator.llm_config, orchestrator.llm_config.reasoning_effort,
                        orchestrator.llm_config.thinking_budget, message_json.len() > 1);
                    skill_usage.model.clone_from(&primary_model);
                }
                if orchestrator.endpoint_settings_profiles.is_empty() {
                    tracing::debug!(request_id = %request_id, iteration,
                        message_count = req.messages.len(), tool_count = req.tools.len(),
                        "Sending request to LLM driver");
                } else {
                    tracing::debug!(request_id = %request_id, iteration,
                        message_count = req.messages.len(), tool_count = req.tools.len(),
                        "Sending captured team request to LLM driver");
                }

                // Stream from the driver (with automatic failover if configured).
                // CH-03: every outcome is recorded against the shared health
                // monitor (when attached) so ModelRouter/ProviderRegistry see
                // it on the very next routing decision, independent of
                // whether failover itself is enabled.
                let primary_provider_id = orchestrator
                    .llm_config
                    .resolved_provider_id
                    .clone()
                    .unwrap_or_else(|| {
                        super::registry::split_model_string_pub(&orchestrator.llm_config.model).0
                    });
                let driver_stream = {
                    let policy = &orchestrator.resilience_policy;
                    let max_attempts = if policy.retries_enabled {
                        policy
                            .retry_max_attempts
                            .min(orchestrator.llm_config.max_retries.saturating_add(1))
                            .max(1)
                    } else {
                        1
                    };
                    let mut retry_backoff_policy = policy.clone();
                    retry_backoff_policy.retry_max_attempts = max_attempts;
                    let retry_driver = Arc::clone(&orchestrator.driver);
                    let retry_orchestrator = orchestrator.clone();
                    let retry_source = attempt_source.clone();
                    let retry_canonical = projection_history.to_vec();
                    let retry_fragments = step_fragments.clone();
                    let retry_model = primary_model.clone();
                    let stream_start_timeout =
                        std::time::Duration::from_millis(policy.stream_start_timeout_ms);
                    let stream_idle_timeout =
                        std::time::Duration::from_millis(policy.stream_idle_timeout_ms);
                    let retry_budget = std::time::Duration::from_millis(policy.retry_budget_ms);
                    let mut adjusted_delay_spent = std::time::Duration::ZERO;
                    let mut attempt = 1_u32;
                    let mut opening_count = 0_u32;
                    let primary = (|| {
                        let retry = opening_count > 0;
                        opening_count += 1;
                        let driver = Arc::clone(&retry_driver);
                        let orchestrator = retry_orchestrator.clone();
                        let source = retry_source.clone();
                        let canonical = retry_canonical.clone();
                        let fragments = retry_fragments.clone();
                        let model = retry_model.clone();
                        let initial_packet = initial_packet.take();
                        let attempt = exact_selected.take().unwrap_or_else(|| orchestrator.model_usage.selected(
                            orchestrator.prepared_attempt_context(&model, &source, &fragments, step), if retry { "retry" } else { "primary" }));
                        async move {
                            attempt.track(async {
                            let profiled = !orchestrator.endpoint_settings_profiles.is_empty();
                            let (mut request, lookup) = if let Some(request) = initial_packet { request } else { orchestrator.prepare_user_attempt(
                                &model,
                                source,
                                &canonical,
                                &fragments,
                            ).await.map_err(|error| super::team_failure::at_stage(
                                error, super::team_failure::TeamFailureStage::Preparation, profiled,
                            ))? };
                            attempt.prepared(orchestrator.prepared_attempt_context(&model, &request, &fragments, step));
                            attempt.bind_prefix(lookup, &request);
                            orchestrator.admit_prepared_user_attempt(&model, &mut request).await.map_err(crate::uar::runtime::cost_budget::mark_unsent_refusal)?;
                            let mut manifest = orchestrator.prepared_attempt_context(&model, &request, &fragments, step);
                            orchestrator.record_skill_projection(&mut manifest, &model, &request, &fragments)?;
                            orchestrator.record_prepared_knowledge(&mut manifest, &request, &fragments);
                            attempt.prepared(manifest.clone());
                            let memory_submission = orchestrator.prepared_memory_submission(&model, &request)?;
                            if let Some(binding) = &orchestrator.team_model_handoff {
                                if let Some(attempt) = &binding.team_attempt {
                                    binding.service.validate_team_model_handoff(attempt).await
                                        .map_err(|error| super::team_failure::at_stage(error.into(),
                                            super::team_failure::TeamFailureStage::Validation, profiled))?;
                                }
                            }
                            if let Some(activation) = &orchestrator.skill_activation {
                                bind_provider_skills(&activation.context, Some(&fragments)).await?;
                            }
                            let open = open_driver_stream(
                                driver.as_ref(),
                                request,
                                stream_start_timeout,
                                stream_idle_timeout,
                                memory_submission,
                                &orchestrator.model_usage,
                            );
                            let open = ProviderKnowledge::open(orchestrator.provider_knowledge.as_ref(), open);
                            let stream = crate::uar::runtime::cost_budget::with_model_retry(retry, open)
                            .await.map_err(|error| super::team_failure::at_stage(error,
                                super::team_failure::TeamFailureStage::Opening, profiled))?;
                            if let Some(binding) = &orchestrator.team_model_handoff {
                                if let Some(attempt) = &binding.team_attempt {
                                    binding.service.record_team_model_handoff(attempt).await
                                        .map_err(|error| super::team_failure::at_stage(error.into(),
                                            super::team_failure::TeamFailureStage::Recording, profiled))?;
                                }
                            }
                            Ok(if orchestrator.model_usage.1 { stream } else { prepend_attempt_manifest(stream, manifest) })
                            }).await
                        }
                    })
                    .retry(retry_backoff_policy.retry_backoff_builder())
                    .when(|error| {
                        policy.retries_enabled
                            && super::ProviderError::from_anyhow(error)
                                .is_some_and(|error| error.is_retryable(policy))
                    })
                    .adjust(|error, proposed_delay| {
                        let proposed_delay = proposed_delay?;
                        let delay = if policy.retry_respect_retry_after {
                            super::ProviderError::from_anyhow(error)
                                .and_then(|error| error.retry_after)
                                .unwrap_or(proposed_delay)
                        } else {
                            proposed_delay
                        };
                        if adjusted_delay_spent.saturating_add(delay) > retry_budget {
                            return None;
                        }
                        adjusted_delay_spent = adjusted_delay_spent.saturating_add(delay);
                        Some(delay)
                    })
                    .notify(|error, delay| {
                        let diagnostic = (!orchestrator.endpoint_settings_profiles.is_empty())
                            .then(|| super::team_failure::diagnostic(error, false));
                        tracing::warn!(
                            request_id = %request_id,
                            iteration,
                            attempt,
                            max_attempts,
                            delay_ms = delay.as_millis(),
                            error = %orchestrator.provider_log_summary(error),
                            code = diagnostic.as_ref().map(|value| value.code.as_str()),
                            diagnostic_reference = diagnostic.as_ref()
                                .and_then(|value| value.protected_diagnostic_ref.as_deref()),
                            source_stage = diagnostic.as_ref().and_then(|value| value.source_stage.as_deref()),
                            category = diagnostic.as_ref().and_then(|value| value.category.as_deref()),
                            http_status = diagnostic.as_ref().and_then(|value| value.http_status),
                            collaboration_code = diagnostic.as_ref()
                                .and_then(|value| value.collaboration_code.as_deref()),
                            "LLM stream creation failed; retrying before semantic events"
                        );
                        attempt = attempt.saturating_add(1);
                    })
                    .await;
                    if iteration == 1 && opening_count == 1 && let Err(error) = &primary
                        && error.downcast_ref::<crate::uar::runtime::cost_budget::UnsentDestinationRefusal>().is_some()
                        && let Some(ranking) = orchestrator.run_model_bindings.as_ref().and_then(|bindings| bindings.initial_ranking.as_ref())
                        && ranking.chosen.get().is_none() && excluded_roots.len() + 1 < ranking.connections.len() {
                        excluded_roots.insert(primary_model.clone());
                        previous_refusal = primary.err();
                        continue 'root_open;
                    }
                    if let Some(bindings) = &orchestrator.run_model_bindings
                        && !primary.as_ref().is_err_and(|error|
                            error.downcast_ref::<crate::uar::runtime::cost_budget::UnsentDestinationRefusal>().is_some()) {
                        bindings.record_root_selection(&primary_model);
                    }
                    match primary {
                        Ok(s) => {
                            tracing::debug!(
                                request_id = %request_id,
                                iteration = iteration,
                                "Driver stream created successfully"
                            );
                            if let Some(health) = &orchestrator.health_monitor {
                                health.record_success(&primary_provider_id).await;
                            }
                            s
                        }
                        Err(e) if Orchestrator::skill_failure(&e).is_some() || crate::uar::runtime::cost_budget::client_failure(&e).is_some() => {
                            // A host budget refusal precedes provider dispatch.
                            // Preserve it without cooling down a healthy provider
                            // or attempting another model for the same refused call.
                            yield orchestrator.provider_failure(&e, false);
                            break 'turn_steps;
                        }
                        Err(e) if Orchestrator::is_destination_admission_failure(&e) => {
                            // Admission failures occur before a provider send.
                            // They must not cool down the primary or manufacture
                            // fallback authority from a rejected destination.
                            yield orchestrator.provider_failure(&e, false);
                            break 'turn_steps;
                        }
                        Err(e) if orchestrator.failover_config.enabled => {
                            if let Some(health) = &orchestrator.health_monitor {
                                health
                                    .record_failure(
                                        &primary_provider_id,
                                        orchestrator.failover_config.error_threshold,
                                        orchestrator.failover_config.cooldown_secs,
                                    )
                                    .await;
                            }
                            let mut fallback_stream = None;
                            let mut fallback_errors = Vec::new();
                            let mut budget_refusals = 0usize;
                            let mut budget_refusal_code: Option<&'static str> = None;
                            for fallback in &orchestrator.fallback_drivers {
                                if let Some(health) = &orchestrator.health_monitor
                                    && !health.is_available(&fallback.provider_id).await
                                {
                                    tracing::info!(
                                        request_id = %request_id,
                                        iteration,
                                        fallback_model = %fallback.model,
                                        fallback_provider = %fallback.provider_id,
                                        "Skipping fallback provider in cooldown"
                                    );
                                    continue;
                                }
                                tracing::warn!(
                                    request_id = %request_id,
                                    iteration,
                                    primary_error = %orchestrator.provider_log_summary(&e),
                                    fallback_model = %fallback.model,
                                    "Primary LLM driver failed; attempting fallback",
                                );
                                let selected = orchestrator.model_usage.selected(orchestrator.prepared_attempt_context(&fallback.model, &attempt_source, &step_fragments, step), "fallback");
                                let (fallback_source, fallback_fit) = match orchestrator
                                    .fit_fallback_request(&fallback.model, &attempt_source)
                                    .await
                                {
                                    Ok(fitted) => fitted,
                                    Err(refusal) => {
                                        selected.refused();
                                        if Orchestrator::skill_failure(&refusal).is_some() {
                                            yield orchestrator.provider_failure(&refusal, false);
                                            return;
                                        }
                                        selected.prepared(serde_json::json!({"failure_code":refusal.downcast_ref::<FallbackBudgetRefusal>()
                                            .map(|budget| budget.code).unwrap_or("destination_preparation_failed")}));
                                        // A local refusal precedes any dispatch and says
                                        // nothing about provider health.
                                        if let Some(budget) = refusal.downcast_ref::<FallbackBudgetRefusal>() {
                                            budget_refusals += 1;
                                            if budget_refusal_code.is_none() {
                                                budget_refusal_code = Some(budget.code);
                                            }
                                        }
                                        tracing::warn!(
                                            request_id = %request_id,
                                            fallback_model = %fallback.model,
                                            refusal = %refusal,
                                            "Fallback destination refused before dispatch",
                                        );
                                        fallback_errors.push(format!("{}: {refusal}", fallback.model));
                                        continue;
                                    }
                                };
                                let fallback_result = selected.track(async { match orchestrator.prepare_user_attempt(
                                    &fallback.model,
                                    fallback_source,
                                    projection_history,
                                    &step_fragments,
                                ).await {
                                    Ok((mut request, lookup)) => {
                                        async {
                                            selected.prepared(orchestrator.prepared_attempt_context(&fallback.model, &request, &step_fragments, step));
                                            selected.bind_prefix(lookup, &request);
                                            orchestrator.admit_prepared_user_attempt(&fallback.model, &mut request).await?;
                                            let mut manifest = orchestrator
                                                .prepared_attempt_context(&fallback.model, &request, &step_fragments, step);
                                            orchestrator.record_skill_projection(&mut manifest, &fallback.model, &request, &step_fragments)?;
                                            orchestrator.record_prepared_knowledge(&mut manifest, &request, &step_fragments);
                                            if let Some(fit) = fallback_fit {
                                                manifest["context_fit"] = fit;
                                            }
                                            selected.prepared(manifest.clone());
                                            if let Some(binding)=&orchestrator.team_model_handoff {if let Some(attempt)=&binding.team_attempt {binding.service.validate_team_model_handoff(attempt).await?;}}
                                            let memory_submission = orchestrator.prepared_memory_submission(&fallback.model, &request)?;
                                            if let Some(activation) = &orchestrator.skill_activation {
                                                bind_provider_skills(&activation.context, Some(&step_fragments)).await?;
                                            }
                                            let open = open_driver_stream(fallback.driver.as_ref(), request, stream_start_timeout, stream_idle_timeout, memory_submission, &orchestrator.model_usage);
                                            let open = ProviderKnowledge::open(orchestrator.provider_knowledge.as_ref(), open);
                                            let stream = crate::uar::runtime::cost_budget::with_model_retry(true, open).await?;
                                            if let Some(binding)=&orchestrator.team_model_handoff {if let Some(attempt)=&binding.team_attempt {binding.service.record_team_model_handoff(attempt).await?;}}
                                            Ok::<_,anyhow::Error>(if orchestrator.model_usage.1 { stream } else { prepend_attempt_manifest(stream,manifest) })
                                        }.await
                                    }
                                    Err(error) => Err(error),
                                } }).await;
                                match fallback_result
                                {
                                    Ok(s) => {
                                        if let Some(health) = &orchestrator.health_monitor {
                                            health.record_success(&fallback.provider_id).await;
                                        }
                                        skill_usage.model = fallback.model.clone();
                                        fallback_stream = Some(s);
                                        break;
                                    }
                                    Err(fe) if Orchestrator::skill_failure(&fe).is_some() || crate::uar::runtime::cost_budget::client_failure(&fe).is_some() => {
                                        yield orchestrator.provider_failure(&fe, false);
                                        return;
                                    }
                                    Err(fe) if Orchestrator::is_destination_admission_failure(&fe) => {
                                        tracing::info!(
                                            request_id = %request_id,
                                            fallback_model = %fallback.model,
                                            error = %orchestrator.provider_log_summary(&fe),
                                            "Skipping fallback rejected by destination admission"
                                        );
                                        fallback_errors.push(format!("{}: admission rejected", fallback.model));
                                    }
                                    Err(fe) => {
                                        if let Some(health) = &orchestrator.health_monitor {
                                            health
                                                .record_failure(
                                                    &fallback.provider_id,
                                                    orchestrator.failover_config.error_threshold,
                                                    orchestrator.failover_config.cooldown_secs,
                                                )
                                                .await;
                                        }
                                        tracing::warn!(
                                            request_id = %request_id,
                                            primary_error = %orchestrator.provider_log_summary(&e),
                                            fallback_error = %orchestrator.provider_log_summary(&fe),
                                            fallback_model = %fallback.model,
                                            "Fallback driver failed; trying the next candidate",
                                        );
                                        fallback_errors.push(format!("{}: {}", fallback.model, orchestrator.provider_log_summary(&fe)));
                                    }
                                }
                            }
                            if let Some(stream) = fallback_stream {
                                stream
                            } else {
                                tracing::error!(
                                    request_id = %request_id,
                                    iteration = iteration,
                                    error = %orchestrator.provider_log_summary(&e),
                                    fallback_errors = ?fallback_errors,
                                    "Primary driver failed; no healthy fallback succeeded",
                                );
                                let fallback_detail = if fallback_errors.is_empty() {
                                    "no healthy fallback available".to_string()
                                } else {
                                    fallback_errors.join("; ")
                                };
                                yield if budget_refusals > 0 && budget_refusals == fallback_errors.len() {
                                    // Every candidate was refused locally, so nothing
                                    // reached a fallback provider.
                                    NormalizedEvent::Error {
                                        message: format!("primary: {e}; fallbacks: {fallback_detail}"),
                                        code: Some(budget_refusal_code.unwrap_or("context_overflow").to_owned()),
                                    }
                                } else if orchestrator.endpoint_settings_profiles.is_empty()
                                    && crate::uar::runtime::cost_budget::client_failure(&e).is_none() {
                                    NormalizedEvent::Error {
                                        message: format!("primary: {e}; fallbacks: {fallback_detail}"),
                                        code: Some(super::ProviderError::from_anyhow(&e)
                                            .map_or("provider_error", super::ProviderError::code).to_owned()),
                                    }
                                } else { orchestrator.provider_failure(&e, false) };
                                break 'turn_steps;
                            }
                        }
                        Err(e) => {
                            if let Some(health) = &orchestrator.health_monitor {
                                health
                                    .record_failure(
                                        &primary_provider_id,
                                        orchestrator.failover_config.error_threshold,
                                        orchestrator.failover_config.cooldown_secs,
                                    )
                                    .await;
                            }
                            tracing::error!(
                                request_id = %request_id,
                                iteration = iteration,
                                error = %orchestrator.provider_log_summary(&e),
                                "Failed to create driver stream"
                            );
                            yield orchestrator.provider_failure(&e, false);
                            break 'turn_steps;
                        }
                    }
                };
                if let Some(snapshot) = &resolved_step {
                    let original_manifest = snapshot.manifest();
                    let mut manifest = crate::uar::runtime::prompt::TurnManifest::from_fragments(
                        snapshot.fragments(), original_manifest.budgets,
                        original_manifest.selected_skills, original_manifest.selected_tools,
                        original_manifest.warnings.iter().map(|warning| orchestrator.secret_scrubber.scrub(warning)),
                    );
                    if let Some(shadow) = original_manifest.shadow { manifest = manifest.with_shadow(shadow); }
                    yield NormalizedEvent::Custom {
                        source: "uar.turn".into(),
                        event_name: "resolved_step".into(),
                        payload: serde_json::json!({
                            "step": snapshot.index(),
                            "model": primary_model,
                            "mcp_catalog": snapshot.mcp_catalog(),
                            "manifest": manifest,
                        }),
                    };
                }

                break 'root_open driver_stream;
                };

                let mut tool_accumulators: BTreeMap<usize, ToolCallAccumulator> = BTreeMap::new();
                let mut assistant_text = String::new();
                let mut has_tool_calls = false;
                let mut finish_reason: Option<String> = None;
                let mut saw_terminal = false;

                futures::pin_mut!(driver_stream);

                loop {
                    let result = match tokio::time::timeout(
                        std::time::Duration::from_millis(
                            orchestrator.resilience_policy.stream_idle_timeout_ms,
                        ),
                        driver_stream.next(),
                    )
                    .await
                    {
                        Ok(Some(result)) => result,
                        Ok(None) => {
                            if !saw_terminal {
                                yield NormalizedEvent::Error {
                                    message: "Provider stream ended without a terminal event".into(),
                                    code: Some("provider_stream_incomplete".into()),
                                };
                                return;
                            }
                            break;
                        },
                        Err(_) => Err(super::ProviderError::timeout(format!(
                            "LLM stream idle timed out after {} ms",
                            orchestrator.resilience_policy.stream_idle_timeout_ms
                        ))
                        .into()),
                    };
                    match result {
                        Ok(event) => {
                            skill_usage.observe(&event);
                            match &event {
                                NormalizedEvent::MessageDelta { text } => {
                                    assistant_text.push_str(text);
                                    if orchestrator.resolved_turn.as_ref().and_then(|turn| turn.response_format())
                                        .is_some_and(super::response_format::ResponseFormat::is_structured) {
                                        // Tool-round prose and unvalidated partial JSON must not
                                        // contaminate the single caller-visible JSON payload.
                                        continue;
                                    }
                                    if !orchestrator.defer_knowledge_answer {
                                        caller_visible_assistant_text.push_str(text);
                                    }
                                }
                                NormalizedEvent::ToolCallDelta {
                                    call_index,
                                    id,
                                    name,
                                    arguments_delta,
                                } => {
                                    has_tool_calls = true;
                                    let acc = tool_accumulators.entry(*call_index).or_default();
                                    if let Err(reason) = super::tool_call_identity::merge(&mut acc.id, id.as_deref()) {
                                        yield orchestrator.provider_failure(&super::tool_call_identity::failure(reason), true);
                                        return;
                                    }
                                    if acc.name.is_none() {
                                        acc.name = name.clone();
                                    }
                                    if let Some(delta) = arguments_delta {
                                        acc.arguments.push_str(delta);
                                    }
                                }
                                NormalizedEvent::ToolCallComplete { call_index, id, name, arguments_json } => {
                                    let completion_only = !tool_accumulators.contains_key(call_index);
                                    let acc = tool_accumulators.entry(*call_index).or_default();
                                    if let Err(reason) = super::tool_call_identity::merge(&mut acc.id, Some(id.as_str())) {
                                        yield orchestrator.provider_failure(&super::tool_call_identity::failure(reason), true);
                                        return;
                                    }
                                    acc.name = Some(name.clone()); acc.arguments = arguments_json.clone();
                                    has_tool_calls = true;
                                    finish_reason = Some("tool_calls".to_string());
                                    // Completion-only adapters still observed a pending call if
                                    // the stream later fails. Give the native host the same
                                    // partial observation as a delta adapter, without publishing
                                    // a completion or authorizing execution before validation.
                                    if completion_only && orchestrator.resolved_turn.as_ref().and_then(|turn| turn.client_tools()).is_none() {
                                        yield NormalizedEvent::ToolCallDelta {
                                            call_index: *call_index,
                                            id: acc.id.as_ref().filter(|id| !id.trim().is_empty()).cloned(),
                                            name: Some(name.clone()),
                                            arguments_delta: Some(arguments_json.clone()),
                                        };
                                    }
                                }
                                NormalizedEvent::Done => {
                                    saw_terminal = true;
                                    // Don't yield Done yet if we have tool calls to process
                                    if !has_tool_calls {
                                        if let Some(format) = orchestrator.resolved_turn.as_ref().and_then(|turn| turn.response_format()) {
                                            let projected = orchestrator.secret_scrubber.scrub(&assistant_text);
                                            if let Err(error) = format.validate_output(&projected) {
                                                yield NormalizedEvent::Error { message: error.to_string(), code: Some("structured_output_invalid".into()) };
                                                return;
                                            }
                                            if format.is_structured() {
                                                yield NormalizedEvent::MessageDelta { text: projected };
                                            }
                                        }
                                        if orchestrator.resolved_turn.as_ref().and_then(|turn| turn.client_tools()).is_some_and(|input| matches!(input.tool_choice, Some(super::ToolChoice::Required | super::ToolChoice::Named(_)))) {
                                            yield NormalizedEvent::Error { message: "Provider completed without required caller tool call".into(), code: Some("client_tool_choice_not_honored".into()) };
                                            return;
                                        }
                                        yield event;
                                        return;
                                    }
                                    continue;
                                }
                                NormalizedEvent::Error { message, .. } => {
                                    yield if orchestrator.endpoint_settings_profiles.is_empty() { event }
                                    else { orchestrator.provider_failure(&anyhow::anyhow!(message.clone()), true) };
                                    return;
                                }
                                _ => {}
                            }
                            match event {
                                // A completion is provisional until terminal EOF and whole-batch
                                // validation. Later fragments can still invalidate its identity.
                                NormalizedEvent::ToolCallComplete { .. } => {}
                                NormalizedEvent::ToolCallDelta { call_index, name, arguments_delta, .. } => {
                                    // Caller metadata remains private until durable host handoff.
                                    if orchestrator.resolved_turn.as_ref().and_then(|turn| turn.client_tools()).is_none() {
                                        let id = tool_accumulators.get(&call_index)
                                            .and_then(|acc| acc.id.as_ref())
                                            .filter(|id| !id.trim().is_empty()).cloned();
                                        yield NormalizedEvent::ToolCallDelta { call_index, id, name, arguments_delta };
                                    }
                                }
                                event => yield event,
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "llm",
                                request_id = %request_id,
                                run_id = orchestrator.resolved_turn.as_ref()
                                    .map(|turn| turn.environment().run_id.as_str()),
                                error_kind = super::ProviderError::from_anyhow(&e)
                                    .map_or("provider_error", super::ProviderError::code),
                                "LLM stream failed mid-response"
                            );
                            yield orchestrator.provider_failure(&e, true);
                            return;
                        }
                    }
                }

                let client_input = orchestrator.resolved_turn.as_ref().and_then(|turn| turn.client_tools());
                if let Err(reason) = super::tool_call_identity::validate_native_batch(
                    tool_accumulators.values().map(|acc| (acc.id.as_deref(), acc.name.as_deref())),
                    |name| client_input.is_some_and(|input| input.owns(name)),
                ) {
                    yield orchestrator.provider_failure(&super::tool_call_identity::failure(reason), true);
                    return;
                }

                // If no tool calls, we're done
                if !has_tool_calls || finish_reason.as_deref() != Some("tool_calls") {
                    tracing::info!(
                        request_id = %request_id,
                        iteration = iteration,
                        has_tool_calls = has_tool_calls,
                        finish_reason = ?finish_reason,
                        "No tool calls to process, completing stream"
                    );
                    yield NormalizedEvent::RuntimeStep {
                        step,
                        kind: RuntimeStepKind::Finished,
                    };
                    yield NormalizedEvent::Done;
                    break;
                }

                tracing::info!(
                    request_id = %request_id,
                    iteration = iteration,
                    accumulator_count = tool_accumulators.len(),
                    "Building tool calls from accumulators"
                );

                // Build tool calls from accumulators
                let (tool_call_indexes, mut tool_calls): (Vec<usize>, Vec<ToolCall>) = tool_accumulators
                    .iter()
                    .filter_map(|(index, acc)| {
                        let id = acc.id.clone()?;
                        let name = acc.name.clone()?;
                        Some((*index, ToolCall {
                            id,
                            call_type: "function".to_string(),
                            function: ToolCallFunction {
                                name,
                                arguments: acc.arguments.clone(),
                            },
                        }))
                    })
                    .unzip();

                let batch_id = Uuid::new_v4().to_string();
                for call in &mut tool_calls {
                    if client_input.is_some_and(|input| input.owns(&call.function.name)) {
                        call.id = format!("uar_client_{}_{}", batch_id, Uuid::new_v4());
                        // Persist exactly the host-redacted public argument bytes.
                        // Schema validation below runs after projection as well.
                        call.function.arguments = orchestrator.secret_scrubber.project_json_text(&call.function.arguments);
                    }
                }
                assistant_text = orchestrator.secret_scrubber.scrub(&assistant_text);
                let caller_calls = tool_calls.iter().filter(|call| client_input.is_some_and(|input| input.owns(&call.function.name))).cloned().collect::<Vec<_>>();
                if let Some(input) = client_input {
                    let choice_honored = match &input.tool_choice {
                        Some(super::ToolChoice::None) => tool_calls.is_empty(),
                        Some(super::ToolChoice::Required) => !caller_calls.is_empty(),
                        Some(super::ToolChoice::Named(name)) => !caller_calls.is_empty() && caller_calls.iter().all(|call| &call.function.name == name),
                        _ => true,
                    };
                    if tool_calls.is_empty() || !choice_honored {
                        yield NormalizedEvent::Error { message: "Provider returned incomplete tool calls or did not honor tool choice".into(), code: Some("client_tool_choice_not_honored".into()) }; return;
                    }
                    if input.parallel_tool_calls == Some(false) && tool_calls.len() > 1 {
                        yield NormalizedEvent::Error { message: "Provider returned parallel caller calls when disabled".into(), code: Some("client_tool_choice_not_honored".into()) }; return;
                    }
                    for call in &caller_calls {
                        let valid = input.tools.iter().find(|schema| schema["function"]["name"].as_str() == Some(call.function.name.as_str()))
                            .and_then(|schema| crate::uar::tools::validate::compile(&schema["function"]["parameters"]).ok())
                            .is_some_and(|validator| crate::uar::tools::validate::validate(&validator, &call.function.arguments).is_ok());
                        if !valid {
                            yield NormalizedEvent::Error { message: "Provider returned invalid caller tool arguments".into(), code: Some("invalid_client_tool_arguments".into()) }; return;
                        }
                    }
                }
                if tool_calls.is_empty() {
                    tracing::warn!(
                        request_id = %request_id,
                        iteration = iteration,
                        "No valid tool calls built from accumulators"
                    );
                    yield NormalizedEvent::RuntimeStep {
                        step,
                        kind: RuntimeStepKind::Finished,
                    };
                    yield NormalizedEvent::Done;
                    break;
                }

                tracing::info!(
                    request_id = %request_id,
                    iteration = iteration,
                    tool_call_count = tool_calls.len(),
                    "Built tool calls, adding to message history"
                );

                // Log each tool call
                for (idx, tc) in tool_calls.iter().enumerate() {
                    tracing::info!(
                        request_id = %request_id,
                        iteration = iteration,
                        tool_index = idx,
                        tool_id = %tc.id,
                        tool_name = %tc.function.name,
                        args_length = tc.function.arguments.len(),
                        "Tool call to execute"
                    );
                    tracing::debug!(
                        request_id = %request_id,
                        tool_id = %tc.id,
                        tool_name = %tc.function.name,
                        "Tool call prepared"
                    );
                }

                for (call_index, call) in tool_call_indexes.iter().copied().zip(&tool_calls) {
                    if !client_input.is_some_and(|input| input.owns(&call.function.name)) {
                        yield NormalizedEvent::ToolCallComplete { call_index, id: call.id.clone(), name: call.function.name.clone(), arguments_json: call.function.arguments.clone() };
                    }
                }
                // Add assistant message with tool calls to history
                message_json.push(serde_json::json!({
                    "role": "assistant",
                    "content": orchestrator.secret_scrubber.scrub(&assistant_text),
                    "tool_calls": tool_calls.iter().map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": tc.call_type,
                            "function": {
                                "name": tc.function.name,
                                "arguments": orchestrator.secret_scrubber.project_json_text(&tc.function.arguments)
                            }
                        })
                    }).collect::<Vec<_>>()
                }));
                canonical_message_json.push(
                    message_json
                        .last()
                        .cloned()
                        .expect("assistant tool-call record was just appended"),
                );

                tracing::debug!(
                    request_id = %request_id,
                    iteration = iteration,
                    "Added assistant message with tool calls to history"
                );

                let batch_descriptors = tool_calls
                    .iter()
                    .map(|call| descriptors.get(&call.function.name).cloned())
                    .collect::<Option<Vec<_>>>();
                let schedulable = batch_descriptors.as_ref().is_some_and(|descriptors| {
                    descriptors.iter().all(|descriptor| {
                        descriptor.approval_class == ApprovalClass::NotRequired
                            && !orchestrator.requires_sandbox(descriptor)
                    })
                });
                let mut admitted_calls = std::collections::VecDeque::new();
                if orchestrator.llm_config.parallel_tool_calls == Some(true)
                    && tool_calls.len() > 1
                    && schedulable
                    && !tool_calls.iter().any(|call|call.function.name=="team_wait")
                {
                    let batch_descriptors = Arc::new(
                        batch_descriptors.expect("schedulable batches have one descriptor per call"),
                    );
                    // Admit in call order before dispatch, so a policy-driven
                    // confirmation never races another tool's execution. The
                    // host gate includes budget admission and runs exactly once.
                    let mut confirmed = false;
                    for (index, (call, descriptor)) in tool_calls.iter()
                        .zip(batch_descriptors.iter()).enumerate()
                    {
                        let arguments = match validate::validate(
                            &descriptor.validator,
                            &call.function.arguments,
                        ) {
                            Ok(arguments) => arguments,
                            Err(error) => {
                                admitted_calls.push_back(Err(error.model_result().to_string()));
                                continue;
                            }
                        };
                        let admitted = match orchestrator
                            .prepare_and_admit_tool_with_history(
                                call.id.clone(),
                                descriptor,
                                arguments,
                                index,
                                serde_json::from_value(serde_json::Value::Array(canonical_message_json.clone())).ok(),
                            )
                            .await
                        {
                            Ok(admitted) => admitted,
                            Err(reason) if reason.is::<KnowledgeBlocked>() || reason.is::<DispatchOutcomeUnknown>() => {
                                let mut released = true;
                                for unused in admitted_calls.drain(..).flatten() {
                                    released &= orchestrator.tool_admission.retire_undispatched(&unused).await.is_ok();
                                }
                                let reason = if released { reason } else { DispatchOutcomeUnknown.into() };
                                yield NormalizedEvent::Error { message: reason.to_string(), code: Some(execution_error_code(&reason).into()) };
                                return;
                            }
                            Err(reason) => {
                                admitted_calls
                                    .push_back(Err(format!("Tool call rejected: {reason}")));
                                confirmed = true;
                                break;
                            }
                        };
                        confirmed = admitted.local_disposition
                            == crate::uar::runtime::tool_admission::LocalAdmissionDisposition::Approved;
                        admitted_calls.push_back(Ok(admitted));
                        if confirmed {
                            // Resume this approved call before asking about the
                            // next. The sequential path consumes these receipts
                            // without repeating approval or charging the budget.
                            break;
                        }
                    }
                    if !confirmed {
                    // Read-only descriptors share the global read lock. Every
                    // mutating, code-executing, or unknown descriptor takes the
                    // write lock and therefore runs alone. Equal read keys also
                    // share a FIFO mutex; distinct or absent keys may overlap.
                    let execution_gate = Arc::new(tokio::sync::RwLock::new(()));
                    let key_gates = Arc::new(
                        batch_descriptors
                            .iter()
                            .filter(|descriptor| descriptor.effect == ToolEffect::ReadOnly)
                            .filter_map(|descriptor| descriptor.concurrency_key.clone())
                            .map(|key| (key, Arc::new(tokio::sync::Mutex::new(()))))
                            .collect::<BTreeMap<_, _>>(),
                    );
                    let executions = futures::stream::iter(tool_calls.iter().cloned().zip(
                        batch_descriptors.iter().cloned(),
                    ).zip(admitted_calls.drain(..)).enumerate().map(|(index, ((call, descriptor), arguments))| {
                        let orchestrator = orchestrator.clone();
                        let execution_gate = Arc::clone(&execution_gate);
                        let key_gates = Arc::clone(&key_gates);
                        let sequence = (u64::from(step) << 32) | index as u64;
                        async move {
                            let admitted = match arguments {
                                Ok(admitted) => admitted,
                                Err(error) => {
                                    let source = Self::canonical_source_for(
                                        &call.function.name,
                                        &descriptor,
                                    );
                                    let outcome = orchestrator
                                        .preserve_terminal_tool_failure(
                                            sequence,
                                            &call.id,
                                            &call.function.name,
                                            source,
                                            error,
                                        )
                                        .await
                                        .map(|content| (content.clone(), content, ToolOutcome::ApplicationFailed));
                                    return (call, outcome);
                                }
                            };
                            let output_policy = descriptor
                                .output_limit
                                .unwrap_or(orchestrator.tool_output_policy);
                            let outcome = if descriptor.effect == ToolEffect::ReadOnly {
                                let _read = execution_gate.read().await;
                                if let Some(key_gate) = descriptor
                                    .concurrency_key
                                    .as_ref()
                                    .and_then(|key| key_gates.get(key))
                                {
                                    let _key = key_gate.lock().await;
                                    orchestrator
                                        .execute_direct_tool(
                                            sequence,
                                            &admitted,
                                            output_policy,
                                        )
                                        .await
                                } else {
                                    orchestrator
                                        .execute_direct_tool(
                                            sequence,
                                            &admitted,
                                            output_policy,
                                        )
                                        .await
                                }
                            } else {
                                let _write = execution_gate.write().await;
                                orchestrator
                                    .execute_direct_tool(
                                        sequence,
                                        &admitted,
                                        output_policy,
                                    )
                                    .await
                            };
                            let outcome = orchestrator.finish_tool_execution(&admitted, outcome).await;
                            (call, outcome)
                        }
                    }))
                    .buffered(8)
                    .collect::<Vec<_>>()
                    .await;

                    for (call, outcome) in executions {
                        let (canonical_content, content, execution_outcome) = match outcome {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                yield NormalizedEvent::Error {
                                    message: error.to_string(),
                                    code: Some(execution_error_code(&error).to_string()),
                                };
                                return;
                            }
                        };
                        let success = execution_outcome.succeeded();
                        yield NormalizedEvent::ToolResult {
                            id: call.id.clone(),
                            name: call.function.name.clone(),
                            content: content.clone(),
                            success,
                        };
                        if execution_outcome == ToolOutcome::OutcomeUnknown {
                            yield NormalizedEvent::Error { message: "MCP outcome unknown; reconcile before another attempt".into(), code: Some("TOOL_OUTCOME_UNKNOWN".into()) };
                            return;
                        }
                        message_json.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": content
                        }));
                        canonical_message_json.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": canonical_content
                        }));
                    }
                    yield NormalizedEvent::RuntimeStep {
                        step,
                        kind: RuntimeStepKind::Finished,
                    };
                    continue;
                    }
                }

                // Execute mutating, approval-gated, sandboxed, or unknown calls
                // sequentially to preserve policy and side-effect ordering.
                for (idx, tool_call) in tool_calls.iter().enumerate() {
                    if client_input.is_some_and(|input| input.owns(&tool_call.function.name)) { continue; }
                    let tool_name = &tool_call.function.name;
                    let sequence = (u64::from(step) << 32) | idx as u64;
                    let Some(descriptor) = descriptors.get(tool_name) else {
                        yield NormalizedEvent::Error {
                            message: format!(
                                "No descriptor exists for requested tool '{tool_name}'"
                            ),
                            code: Some("UNKNOWN_TOOL_STATE_UNRECOVERED".to_string()),
                        };
                        return;
                    };
                    let preadmitted = admitted_calls.pop_front();
                    let admission = match preadmitted {
                        Some(admitted) => admitted,
                        None => match validate::validate(
                            &descriptor.validator,
                            &tool_call.function.arguments,
                        ) {
                            Ok(arguments) => match orchestrator
                                .prepare_and_admit_tool_with_history(
                                    tool_call.id.clone(),
                                    descriptor,
                                    arguments,
                                    idx,
                                    serde_json::from_value(serde_json::Value::Array(canonical_message_json.clone())).ok(),
                                )
                                .await {
                                    Err(reason) if reason.is::<KnowledgeBlocked>() || reason.is::<DispatchOutcomeUnknown>() => {
                                        yield NormalizedEvent::Error { message: reason.to_string(), code: Some(execution_error_code(&reason).into()) };
                                        return;
                                    }
                                    result => result.map_err(|reason| format!("Tool call rejected: {reason}")),
                                },
                            Err(error) => Err(error.model_result().to_string()),
                        },
                    };
                    let admitted = match admission {
                        Ok(admitted) => admitted,
                        Err(error) => {
                            let source = Self::canonical_source_for(tool_name, descriptor);
                            let content = match orchestrator
                                .preserve_terminal_tool_failure(
                                    sequence,
                                    &tool_call.id,
                                    tool_name,
                                    source,
                                    error,
                                )
                                .await
                            {
                                Ok(content) => content,
                                Err(error) => {
                                    yield NormalizedEvent::Error {
                                        message: error.to_string(),
                                        code: Some(
                                            "TERMINAL_RESULT_PERSISTENCE_FAILED".to_string(),
                                        ),
                                    };
                                    return;
                                }
                            };
                            yield NormalizedEvent::ToolResult {
                                id: tool_call.id.clone(),
                                name: tool_name.clone(),
                                content: content.clone(),
                                success: false,
                            };
                            message_json.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": tool_call.id,
                                "content": content
                            }));
                            canonical_message_json.push(
                                message_json
                                    .last()
                                    .cloned()
                                    .expect("invalid tool result was just appended"),
                            );
                            continue;
                        }
                    };
                    let arguments = &admitted.prepared.validated_arguments;
                    let output_policy = descriptor
                        .output_limit
                        .unwrap_or(orchestrator.tool_output_policy);

                    tracing::info!(
                        request_id = %request_id,
                        iteration = iteration,
                        tool_index = idx,
                        tool_id = %tool_call.id,
                        tool_name = %tool_name,
                        "Executing tool call"
                    );

                    // Determine sandbox routing
                    let sandbox_required = orchestrator.requires_sandbox(&descriptor);
                    let sandbox_attempt = sandbox_required.then(|| orchestrator.sandbox_runner.clone()).flatten()
                        .filter(|runner| runner.enforces_isolation());

                    let outcome: anyhow::Result<(String, String, ToolOutcome)> = if sandbox_required && sandbox_attempt.is_none() {
                        let error = "Tool execution rejected: required sandbox isolation is unavailable";
                        orchestrator
                            .preserve_terminal_tool_failure(
                                sequence,
                                &tool_call.id,
                                tool_name,
                                crate::uar::persistence::agent_threads::CanonicalReceiptSource::Sandbox,
                                error.to_string(),
                            )
                            .await
                            .map(|content| (content.clone(), content, ToolOutcome::ApplicationFailed))
                    } else if let Some(runner) = sandbox_attempt {
                        let request = match orchestrator.native_skills.get(tool_name).await {
                            Some(tool) => tool.sandbox_request((*arguments).clone()),
                            None => Err(anyhow::anyhow!("MCP tool binding has no sandbox execution adapter")),
                        };
                        if let Ok(exec_req) = request {
                            let lang = exec_req.language.clone();
                            tracing::info!(
                                request_id = %request_id,
                                iteration = iteration,
                                tool_id = %tool_call.id,
                                tool_name = %tool_name,
                                language = ?lang,
                                "Executing tool in the bound sandbox"
                            );
                            let dispatched = orchestrator.dispatch_tool(&admitted, ToolExecutionKind::RuntimeNative, async {
                                match &orchestrator.sandbox_scope {
                                    Some(scope) => scope.execute(runner, exec_req).await,
                                    None => Err(crate::sandbox::execution::SandboxExecutionError::Unavailable),
                                }
                            }).await;
                            match dispatched {
                                Err(error) => Err(error),
                                Ok(outcome) => match outcome {
                                    Ok(result) => {
                                        let value = serde_json::json!({
                                            "exit_code": result.exit_code,
                                            "stdout": result.stdout.clone(),
                                            "stderr": result.stderr.clone(),
                                        });
                                        orchestrator.preserve_canonical_tool_result(
                                            sequence,
                                            &tool_call.id,
                                            tool_name,
                                            crate::uar::persistence::agent_threads::CanonicalReceiptSource::Sandbox,
                                            if result.exit_code == 0 { ToolOutcome::Succeeded } else { ToolOutcome::ApplicationFailed },
                                            value,
                                            Vec::new(),
                                            true,
                                            0,
                                        ).await.and_then(|stored| {
                                            let canonical = serde_json::to_string(&stored)?;
                                            if result.exit_code == 0 {
                                                Ok((canonical, format!("exit_code: {}\nstdout:\n{}\nstderr:\n{}",
                                                    result.exit_code, result.stdout, result.stderr), ToolOutcome::Succeeded))
                                            } else {
                                                Ok((canonical, serde_json::json!({
                                                    "status": "error",
                                                    "tool_call_id": tool_call.id,
                                                    "tool": tool_name,
                                                    "provenance": {
                                                        "source": "sandbox",
                                                        "terminal_state": "failed",
                                                        "observed_by": "trusted_host"
                                                    },
                                                    "result": stored,
                                                }).to_string(), ToolOutcome::ApplicationFailed))
                                            }
                                        })
                                    }
                                    Err(error) => orchestrator
                                        .preserve_terminal_tool_failure(
                                            sequence,
                                            &tool_call.id,
                                            tool_name,
                                            crate::uar::persistence::agent_threads::CanonicalReceiptSource::Sandbox,
                                            error.to_string(),
                                        )
                                        .await
                                        .map(|content| (content.clone(), content, ToolOutcome::ApplicationFailed)),
                                }
                            }
                        } else {
                            let error = "Tool execution rejected: no sandbox adapter for this tool call";
                            orchestrator
                                .preserve_terminal_tool_failure(
                                    sequence,
                                    &tool_call.id,
                                    tool_name,
                                    crate::uar::persistence::agent_threads::CanonicalReceiptSource::Sandbox,
                                    error.to_string(),
                                )
                                .await
                                .map(|content| (content.clone(), content, ToolOutcome::ApplicationFailed))
                        }
                    } else {
                        orchestrator
                            .execute_direct_tool(
                                sequence,
                                &admitted,
                                output_policy,
                            )
                            .await
                    };
                    let outcome = orchestrator.finish_tool_execution(&admitted, outcome).await;
                    let (canonical_content, content, execution_outcome) = match outcome {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            yield NormalizedEvent::Error {
                                message: error.to_string(),
                                code: Some(execution_error_code(&error).to_string()),
                            };
                            return;
                        }
                    };
                    let success = execution_outcome.succeeded();
                    let content =
                        crate::uar::runtime::context::truncate::formatted_truncate_for_model(
                            &content,
                            output_policy,
                            &orchestrator.llm_config.model,
                        );

                    // Emit tool result event
                    yield NormalizedEvent::ToolResult {
                        id: tool_call.id.clone(),
                        name: tool_name.clone(),
                        content: content.clone(),
                        success,
                    };

                    if execution_outcome == ToolOutcome::OutcomeUnknown {
                        yield NormalizedEvent::Error { message: "MCP outcome unknown; reconcile before another attempt".into(), code: Some("TOOL_OUTCOME_UNKNOWN".into()) };
                        return;
                    }
                    if success && tool_name == "team_wait" {
                        if let Some(tool) = orchestrator.native_skills.get(tool_name).await {
                            let remaining=tool_calls.iter().skip(idx+1).map(|call|crate::uar::domain::team_wait::UnexecutedTeamToolCall{tool_call_id:call.id.clone(),disposition:"not-executed-due-to-yield".into()}).collect();
                            match tool.finish_team_yield(remaining).await {
                                Ok(Some(_)) => { yield NormalizedEvent::RuntimeStep {step,kind:RuntimeStepKind::Finished}; yield NormalizedEvent::Done; return; },
                                Ok(None) => {},
                                Err(_) => {yield NormalizedEvent::Error{message:"TEAM_EFFECTS_UNCERTAIN".into(),code:Some("TEAM_EFFECTS_UNCERTAIN".into())};return;}
                            }
                        }
                    }
                    // Add tool result to message history
                    message_json.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tool_call.id,
                        "content": content
                    }));
                    canonical_message_json.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tool_call.id,
                        "content": canonical_content
                    }));

                    tracing::debug!(
                        request_id = %request_id,
                        iteration = iteration,
                        tool_id = %tool_call.id,
                        "Added tool result to message history"
                    );
                }

                if !caller_calls.is_empty() {
                    let saved = async {
                        let input = client_input.ok_or_else(|| anyhow::anyhow!("client_tools_missing"))?;
                        let turn = orchestrator.resolved_turn.as_ref().ok_or_else(|| anyhow::anyhow!("client_tool_turn_missing"))?;
                        let owner = turn.verified_owner().ok_or_else(|| anyhow::anyhow!("client_tools_require_authenticated_owner"))?;
                        let store = orchestrator.canonical_receipt_store.as_ref().ok_or_else(|| anyhow::anyhow!("durable_client_tools_unsupported"))?;
                        anyhow::ensure!(store.supports_durable_client_tools(), "durable_client_tools_unsupported");
                        let mut visible = input.visible_history.as_ref().unwrap_or(&input.history).clone();
                        visible.push(serde_json::json!({"role":"assistant", "content":orchestrator.secret_scrubber.scrub(&caller_visible_assistant_text), "tool_calls":caller_calls}));
                        let (agent_id, source_run_id, session_id, execution_source, graph_state) =
                            if let Some(binding) = &input.delegation {
                                anyhow::ensure!(binding.executing_run_id == turn.environment().run_id,
                                    "graph_caller_execution_binding_conflict");
                                (binding.root_agent_id.clone(), binding.root_run_id.clone(),
                                    binding.root_session_id.clone(),
                                    Some(crate::uar::persistence::client_tools::ClientToolExecutionSource {
                                        agent_id: turn.artifact().id.clone(),
                                        run_id: binding.executing_run_id.clone(),
                                        thread_id: binding.executing_thread_id.clone(),
                                    }), input.graph_state.clone())
                            } else {
                                (turn.artifact().id.clone(), turn.environment().run_id.clone(),
                                    turn.environment().session_id.clone(), None,
                                    orchestrator.client_graph_state.clone())
                            };
                        let mut graph_state = graph_state;
                        if let (Some(source), Some(state)) = (&execution_source, &mut graph_state)
                            && state.pointer("/data/_uar_modeled_root_destination").and_then(serde_json::Value::as_str).is_some()
                        {
                            let data = state.get_mut("data").and_then(serde_json::Value::as_object_mut)
                                .ok_or_else(|| anyhow::anyhow!("graph_caller_state_invalid"))?;
                            data.insert("_uar_delegated_caller_batch".into(), serde_json::json!({
                                "batch": &batch_id, "source": source, "root": &source_run_id,
                            }));
                        }
                        let pending = crate::uar::persistence::client_tools::ClientToolContinuation {
                            owner_key: owner.session_owner_key()?, tenant_id: owner.tenant_id().map(str::to_owned),
                            agent_id, batch_id: batch_id.clone(), protocol: input.protocol.clone(),
                            source_run_id, execution_source, source_settled: false,
                            session_id: Some(session_id),
                            graph_state,
                            output_token_cap: turn.output_token_cap(),
                            budget_snapshot: Some(orchestrator.client_tool_budget.as_ref()
                                .ok_or_else(|| anyhow::anyhow!("client_tool_budget_missing"))?.snapshot_client_handoff()?),
                            canonical_transcript: serde_json::Value::Array(canonical_message_json.clone()),
                            visible_transcript: serde_json::Value::Array(visible),
                            client_schemas: serde_json::json!({"tools":input.tools,"tool_choice":input.tool_choice,"parallel_tool_calls":input.parallel_tool_calls}),
                            pending_call_ids: caller_calls.iter().map(|call| call.id.clone()).collect(),
                            state: crate::uar::persistence::client_tools::ClientToolContinuationState::Pending,
                            result_batch: None, completed_run_id: None, completed_response: None, completed_events: Vec::new(),
                        };
                        orchestrator.require_current_skills(None).await?;
                        anyhow::ensure!(store.create_client_tool_continuation(&pending).await?, "client_tool_batch_conflict");
                        Ok::<(), anyhow::Error>(())
                    }.await;
                    if let Err(error) = saved {
                        let (code, message) = Self::skill_failure(&error).or_else(|| crate::uar::runtime::cost_budget::client_failure(&error))
                            .unwrap_or_else(|| ("client_tool_handoff_persistence_failed", error.to_string()));
                        yield NormalizedEvent::Error { message, code: Some(code.into()) };
                        return;
                    }
                    yield NormalizedEvent::ClientToolsRequested { batch_id, calls: caller_calls };
                    yield NormalizedEvent::Done;
                    return;
                }
                tracing::info!(
                    request_id = %request_id,
                    iteration = iteration,
                    "All tool calls executed, continuing to next iteration"
                );

                // This iteration's tool work is done; the loop cycles for the
                // next response.
                yield NormalizedEvent::RuntimeStep {
                    step,
                    kind: RuntimeStepKind::Finished,
                };

                // Continue the loop to get the next response
            }
        };

        // Keep raw producer accumulators private for admission/execution. The
        // returned stream is a content copy with independent bounded tails.
        Ok(async_stream::stream! {
            let mut projection = crate::uar::runtime::turn::host::ProjectedEventStream::new(output_capture);
            futures::pin_mut!(stream);
            while let Some(event) = stream.next().await {
                for event in projection.push(event) { yield event; }
            }
            for event in projection.finish() { yield event; }
        })
    }

    /// Non-streaming chat for simple requests (e.g., title generation).
    ///
    /// This collects all message deltas into a single string response.
    pub async fn chat_non_streaming(&self, mut messages: Vec<Message>) -> anyhow::Result<String> {
        for message in &mut messages {
            self.secret_scrubber.project_message(message);
        }
        let request_id = Uuid::new_v4().to_string();
        let tools = Vec::new(); // No tools for simple requests

        tracing::debug!(
            request_id = %request_id,
            message_count = messages.len(),
            "Starting non-streaming chat"
        );

        let mut message_json: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| serde_json::to_value(m).unwrap_or_default())
            .collect();
        crate::uar::runtime::context::normalize::normalize_provider_messages(&mut message_json)?;

        let req = LlmRequest {
            messages: message_json,
            tools,
            output_token_cap: None,
            tool_choice: None,
            parallel_tool_calls: None,
            cache_strategy: None,
            thinking_config: None,
            anthropic_system: None,
            extra_params: None,
            budget_contract: self.request_budget_contract.clone(),
        };

        let canonical = req.messages.clone();
        let fragments = self.canonical_fragments.as_deref().unwrap_or(&[]);
        let selected = self.model_usage.selected(self.attempt_manifest(&self.primary_destination, &req), "non_streaming");
        let mut stream = selected.track(async {
            let (mut req, lookup) = self.prepare_attempt(&self.primary_destination, req, &canonical, fragments).await?;
            selected.bind_prefix(lookup, &req);
            self.admit_prepared_user_attempt(&self.primary_destination, &mut req).await?;
            selected.prepared(self.attempt_manifest(&self.primary_destination, &req));
            if let Some(activation) = &self.skill_activation {
                bind_provider_skills(&activation.context, Some(fragments)).await?;
            }
            record_attempt_opening();
            ProviderKnowledge::open(self.provider_knowledge.as_ref(), self.driver.stream(req)).await
        }).await?;
        let mut content = String::new();
        let mut saw_terminal = false;

        while let Some(event_result) = stream.next().await {
            match event_result {
                Ok(NormalizedEvent::MessageDelta { text }) => {
                    content.push_str(&text);
                }
                Ok(NormalizedEvent::Done) => saw_terminal = true,
                Ok(NormalizedEvent::Error { message, .. }) => {
                    return Err(anyhow::anyhow!(self.secret_scrubber.scrub(&message)));
                }
                Err(e) => {
                    let message = self.secret_scrubber.scrub(&e.to_string());
                    tracing::error!(request_id = %request_id, error = %message, "Error in stream");
                    return Err(anyhow::anyhow!(message));
                }
                _ => {} // Ignore other events
            }
        }

        if !saw_terminal {
            return Err(super::ProviderError::new(
                None,
                super::ProviderErrorKind::Stream,
                None,
                "Provider stream ended without a terminal event",
            )
            .into());
        }

        tracing::debug!(
            request_id = %request_id,
            content_length = content.len(),
            "Non-streaming chat completed"
        );

        let _lease = match &self.provider_knowledge {
            Some(binding) => Some(binding.authority.lease(&binding.lineage).await?),
            None => None,
        };
        Ok(self.secret_scrubber.scrub(&content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock_driver::MockLlmDriver;
    use crate::uar::runtime::native_skill::NativeSkill;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Debug, Default)]
    struct FailingDriver {
        requests: Mutex<Vec<LlmRequest>>,
    }

    #[async_trait::async_trait]
    impl LlmDriver for FailingDriver {
        async fn stream(
            &self,
            req: LlmRequest,
        ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<NormalizedEvent>> + Send>>>
        {
            self.requests.lock().expect("requests lock").push(req);
            Err(anyhow::anyhow!("stub primary failure"))
        }
    }

    fn usage_report(input: u32, output: u32, read: Option<u32>, creation: Option<u32>) -> NormalizedEvent {
        NormalizedEvent::Usage {
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: input + output,
            cached_tokens: read,
            cache_creation_tokens: creation,
            uncached_input_tokens: None,
        }
    }

    #[tokio::test]
    async fn usage_completeness_follows_actual_two_call_tool_loops() {
        for (first, second, expected) in [
            (None, Some((7, 5, Some(3), Some(2))), (None, None, None, None)),
            (Some((7, 5, Some(3), Some(2))), None, (None, None, None, None)),
            (Some((7, 5, Some(3), Some(2))), Some((11, 13, Some(1), Some(4))), (Some(18), Some(18), Some(4), Some(6))),
            (Some((0, 0, Some(0), Some(0))), Some((0, 0, Some(0), Some(0))), (Some(0), Some(0), Some(0), Some(0))),
            (Some((7, 5, None, Some(2))), Some((11, 13, Some(1), Some(4))), (Some(18), Some(18), None, Some(6))),
            (Some((7, 5, Some(3), None)), Some((11, 13, Some(1), Some(4))), (Some(18), Some(18), Some(4), None)),
        ] {
            let mut tool_step = Vec::new();
            if let Some((input, output, read, creation)) = first {
                tool_step.push(usage_report(input, output, read, creation));
                tool_step.push(usage_report(input, output, read, creation));
            }
            tool_step.extend([
                NormalizedEvent::ToolCallComplete {
                    call_index: 0, id: "usage-tool-call".into(), name: "a2ui_render".into(),
                    arguments_json: "{\"messages\":[]}".into(),
                },
                NormalizedEvent::Done,
            ]);
            let mut final_step = Vec::new();
            if let Some((input, output, read, creation)) = second {
                final_step.push(usage_report(input, output, read, creation));
            }
            final_step.extend([
                NormalizedEvent::MessageDelta { text: "complete".into() }, NormalizedEvent::Done,
            ]);
            let driver = Arc::new(MockLlmDriver::new(vec![tool_step, final_step]));
            let skills = Arc::new(NativeSkillRegistry::new());
            skills.register(RenderSkill).await.expect("usage tool registers");
            let observed = ModelUsageObservation::default();
            let orchestrator = Orchestrator::from_driver(
                LlmConfig::default(), Arc::new(McpRegistry::empty()), skills, driver.clone(),
            ).with_model_usage(observed.clone());
            let events = orchestrator.chat("render once").await.expect("tool loop opens")
                .collect::<Vec<_>>().await;
            assert!(!events.iter().any(|event| matches!(event, NormalizedEvent::Error { .. })));
            assert_eq!(driver.call_count(), 2);
            assert!(driver.requests()[1].messages.iter().any(|message| {
                message.get("tool_call_id").and_then(serde_json::Value::as_str) == Some("usage-tool-call")
            }));
            let totals = observed.totals();
            assert_eq!(totals.submitted_calls, 2);
            assert_eq!(totals.unresolved_calls, 0);
            assert_eq!((totals.input, totals.output, totals.cache_read, totals.cache_creation), expected);
        }
    }

    #[test]
    fn native_uncached_input_remains_independent_of_cache_availability() {
        let observation = ModelUsageObservation::default();
        let first = observation.begin_call();
        first.submitted();
        first.observe(&NormalizedEvent::Usage {
            prompt_tokens: 12, completion_tokens: 5, total_tokens: 17,
            cached_tokens: Some(3), cache_creation_tokens: Some(2),
            uncached_input_tokens: Some(7),
        });
        let second = observation.begin_call();
        second.submitted();
        second.observe(&NormalizedEvent::Usage {
            prompt_tokens: 7, completion_tokens: 5, total_tokens: 12,
            cached_tokens: None, cache_creation_tokens: None,
            uncached_input_tokens: Some(7),
        });
        let totals = observation.totals();
        assert_eq!(totals.input, Some(19));
        assert_eq!(totals.uncached_input, Some(14));
        assert_eq!(totals.cache_read, None);
        assert_eq!(totals.cache_creation, None);

        let unsupported = ModelUsageObservation::default();
        let call = unsupported.begin_call();
        call.submitted();
        call.observe(&usage_report(7, 5, None, None));
        assert_eq!(unsupported.totals().input, Some(7));
        assert_eq!(unsupported.totals().uncached_input, None);
    }

    struct UsageOpeningDriver {
        first: &'static str,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl LlmDriver for UsageOpeningDriver {
        async fn stream(&self, _: LlmRequest) -> anyhow::Result<DriverEventStream> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                match self.first {
                    "local_refusal" => {
                        record_provider_preparation();
                        return Err(super::super::ProviderError::invalid_request("local fixture refusal").into());
                    }
                    "unknown" => return Err(anyhow::anyhow!("uninstrumented fixture outcome")),
                    "submitted_missing" => {
                        record_provider_submission();
                        return Err(super::super::ProviderError::timeout("submitted fixture timeout").into());
                    }
                    "submitted_known" => {
                        record_provider_submission();
                        return Ok(Box::pin(futures::stream::iter([
                            Ok(usage_report(7, 5, Some(3), Some(2))),
                            Err(super::super::ProviderError::timeout("prelude failure").into()),
                        ])));
                    }
                    "pending_known" => {
                        record_provider_submission();
                        return Ok(Box::pin(futures::stream::once(async {
                            Ok(usage_report(7, 5, Some(3), Some(2)))
                        }).chain(futures::stream::pending())));
                    }
                    _ => unreachable!("fixture mode"),
                }
            }
            Ok(Box::pin(futures::stream::iter([
                Ok(usage_report(11, 13, Some(1), Some(4))),
                Ok(NormalizedEvent::MessageDelta { text: "complete".into() }),
                Ok(NormalizedEvent::Done),
            ])))
        }
    }

    #[tokio::test]
    async fn usage_completeness_includes_retry_fallback_and_unknown_openings() {
        use crate::uar::settings::resilience_policy::ResiliencePolicy;
        for fallback in [false, true] {
            for first in ["submitted_missing", "submitted_known", "local_refusal", "unknown"] {
                if !fallback && matches!(first, "local_refusal" | "unknown") {
                    continue; // These failures are deliberately non-retryable.
                }
                let observed = ModelUsageObservation::default();
                let primary = Arc::new(UsageOpeningDriver { first, calls: AtomicUsize::new(0) });
                let final_driver = Arc::new(MockLlmDriver::new(vec![vec![
                    usage_report(11, 13, Some(1), Some(4)),
                    NormalizedEvent::MessageDelta { text: "complete".into() }, NormalizedEvent::Done,
                ]]));
                let config = LlmConfig { max_retries: 1, ..Default::default() };
                let mut orchestrator = Orchestrator::from_driver(
                    config, Arc::new(McpRegistry::empty()), Arc::new(NativeSkillRegistry::new()), primary.clone(),
                ).with_model_usage(observed.clone()).with_resilience_policy(ResiliencePolicy {
                    retries_enabled: !fallback, retry_max_attempts: 2,
                    retry_base_delay_ms: 1, retry_max_delay_ms: 1, retry_jitter_mode: "none".into(),
                    ..Default::default()
                });
                if fallback {
                    orchestrator = orchestrator.with_failovers(
                        vec![("external/usage-fallback".into(), final_driver.clone())],
                        FailoverConfig { enabled: true, ..Default::default() },
                    );
                }
                let events = orchestrator.chat("complete").await.expect("usage attempt opens")
                    .collect::<Vec<_>>().await;
                assert!(!events.iter().any(|event| matches!(event, NormalizedEvent::Error { .. })));
                assert_eq!(primary.calls.load(Ordering::SeqCst), if fallback { 1 } else { 2 });
                let totals = observed.totals();
                assert_eq!(totals.submitted_calls, if matches!(first, "local_refusal" | "unknown") { 1 } else { 2 });
                assert_eq!(totals.unresolved_calls, usize::from(first == "unknown"));
                let expected = match first {
                    "local_refusal" => (Some(11), Some(13), Some(1), Some(4)),
                    "submitted_known" => (Some(18), Some(18), Some(4), Some(6)),
                    _ => (None, None, None, None),
                };
                assert_eq!((totals.input, totals.output, totals.cache_read, totals.cache_creation), expected);
                if first == "submitted_known" {
                    let calls = observed.0.lock().expect("usage observation");
                    assert_eq!(*calls[0].usage.lock().expect("first report"), Some((7, 5, Some(3), Some(2), Some(2))));
                }
            }
        }
    }

    #[tokio::test]
    async fn cancelled_opening_retains_submitted_prelude_usage() {
        let observed = ModelUsageObservation::default();
        let driver = UsageOpeningDriver { first: "pending_known", calls: AtomicUsize::new(0) };
        let request = LlmRequest {
            messages: vec![], tools: vec![], tool_choice: None, parallel_tool_calls: None,
            output_token_cap: None, cache_strategy: None, thinking_config: None,
            anthropic_system: None, extra_params: None, budget_contract: None,
        };
        let opening = open_driver_stream(&driver, request, std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(30), None, &observed);
        let mut opening = Box::pin(opening);
        assert!(futures::poll!(&mut opening).is_pending());
        drop(opening);
        assert_eq!(observed.totals(), ModelUsageTotals {
            submitted_calls: 1, unresolved_calls: 0, input: Some(7), output: Some(5),
            cache_read: Some(3), cache_creation: Some(2), uncached_input: Some(2),
        });
        // An additional real submission without a report must not erase the
        // retained first report or advertise its partial total as complete.
        let missing = observed.begin_call();
        missing.submitted();
        assert_eq!(observed.totals().input, None);
        assert_eq!(*observed.0.lock().expect("calls")[0].usage.lock().expect("known report"),
            Some((7, 5, Some(3), Some(2), Some(2))));
    }

    struct RenderSkill;

    #[tokio::test]
    async fn memory_submission_requires_retained_system_content_and_provider_response() {
        use crate::uar::memory::context_builder::{MemoryContextProvenance, MemoryContextStatus};
        for (retained, provider_error, selected, metadata_first) in [
            (true, false, true, false),
            (false, false, true, false),
            (true, true, true, false),
            (true, false, false, false),
            (true, false, true, true),
        ] {
            let fragment = "<memory-context>synthetic indigo orchard</memory-context>";
            let driver = Arc::new(MockLlmDriver::new(vec![if provider_error {
                vec![
                    NormalizedEvent::Error {
                        message: "synthetic refusal".into(),
                        code: Some("fixture_refusal".into()),
                    },
                    NormalizedEvent::Done,
                ]
            } else {
                let mut events = Vec::new();
                if metadata_first {
                    events.push(NormalizedEvent::Custom {
                        source: "synthetic-provider".into(),
                        event_name: "metadata".into(),
                        payload: serde_json::json!({"synthetic":true}),
                    });
                }
                events.extend([
                    NormalizedEvent::MessageDelta {
                        text: "observed".into(),
                    },
                    NormalizedEvent::Done,
                ]);
                events
            }]));
            let orchestrator = Orchestrator::from_driver(
                LlmConfig::default(),
                Arc::new(McpRegistry::empty()),
                Arc::new(NativeSkillRegistry::new()),
                driver.clone(),
            )
            .with_resilience_policy(crate::uar::settings::resilience_policy::ResiliencePolicy {
                retries_enabled: false,
                ..Default::default()
            })
            .with_memory_context_observation(
                Some(MemoryContextProvenance {
                    status: if selected {
                        MemoryContextStatus::SelectedPrepared
                    } else {
                        MemoryContextStatus::NoMatch
                    },
                    reason_code: "synthetic_selection".into(),
                    retrieval_method: "owner_scoped_hybrid".into(),
                    memory_ids: vec!["synthetic-memory-id".into()],
                }),
                Some(fragment.into()),
            );
            let history: Vec<Message> = serde_json::from_value(serde_json::json!([
                {"role":"system","content":if retained { fragment } else { "bounded system content" }},
                // A matching user string never substitutes for retained system context.
                {"role":"user","content":fragment}
            ])).unwrap();
            let events = orchestrator
                .chat_with_history(history)
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
            let receipts = events
                .iter()
                .filter_map(|event| match event {
                    NormalizedEvent::MemoryContextSubmitted {
                        memory_ids,
                        request_content_sha256,
                        ..
                    } => Some((memory_ids, request_content_sha256)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                receipts.len(),
                usize::from(retained && !provider_error && selected)
            );
            if let Some((ids, digest)) = receipts.first() {
                assert_eq!(ids.as_slice(), ["synthetic-memory-id"]);
                let requests = driver.requests();
                let request = requests.last().unwrap();
                let expected = serde_json::to_vec(&serde_json::json!({"messages":request.messages,"anthropic_system":request.anthropic_system})).unwrap();
                assert_eq!(
                    **digest,
                    Sha256::digest(expected)
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                );
                assert!(
                    !serde_json::to_string(&events)
                        .unwrap()
                        .contains("indigo orchard")
                );
            }
        }
    }

    struct SearchSkill {
        calls: Arc<AtomicUsize>,
    }

    struct LargeResultSkill;

    struct IdentityReadSkill {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl NativeSkill for IdentityReadSkill {
        fn name(&self) -> &str {
            "search_web"
        }
        fn description(&self) -> &str {
            "Read-only identity regression fixture"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"query":{"type":"string"}}})
        }
        fn effect(&self) -> ToolEffect {
            ToolEffect::ReadOnly
        }
        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<serde_json::Value> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(args)
        }
    }

    fn identity_delta(index: usize, id: Option<&str>) -> NormalizedEvent {
        NormalizedEvent::ToolCallDelta {
            call_index: index,
            id: id.map(str::to_owned),
            name: Some("search_web".into()),
            arguments_delta: Some(r#"{"query":"identity fixture"}"#.into()),
        }
    }

    fn identity_complete(index: usize, id: &str) -> NormalizedEvent {
        NormalizedEvent::ToolCallComplete {
            call_index: index,
            id: id.into(),
            name: "search_web".into(),
            arguments_json: r#"{"query":"identity fixture"}"#.into(),
        }
    }

    fn identity_turn(run_id: &str, caller_tools: bool) -> crate::uar::runtime::turn::ResolvedTurn {
        use crate::uar::domain::policy::{PolicyResolutionInput, resolve_run_policy};
        use crate::uar::runtime::turn::{
            ResolvedTurn, TurnEnvironment, client_tools::ClientToolInput,
        };

        let caller = caller_tools.then(|| ClientToolInput {
            tools: vec![serde_json::json!({"type":"function","function":{
                "name":"caller_tool","parameters":{"type":"object"}
            }})],
            tool_choice: Some(super::super::ToolChoice::Auto),
            parallel_tool_calls: None,
            history: Vec::new(),
            visible_history: None,
            graph_state: None,
            output_token_cap: None,
            budget_snapshot: None,
            delegation: None,
            protocol: "openai".into(),
        });
        if let Some(input) = &caller {
            input.validate().unwrap();
        }
        ResolvedTurn::new(
            crate::uar::defaults::default_agent(),
            resolve_run_policy(PolicyResolutionInput::default()),
            TurnEnvironment {
                run_id: run_id.into(),
                owner_id: "identity-owner".into(),
                session_id: "identity-session".into(),
            },
            LlmConfig::default(),
            Vec::new(),
        )
        .with_client_tools(caller)
    }

    #[tokio::test]
    async fn native_identity_malformed_batches_never_publish_complete_or_reach_effects() {
        for (parallel, caller_tools) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut cases = vec![
                vec![identity_delta(0, None)],
                vec![identity_delta(0, Some("")), identity_complete(0, "")],
                vec![identity_delta(0, Some(" \t")), identity_complete(0, " \t")],
                vec![
                    identity_delta(0, Some("private-first")),
                    identity_complete(0, "private-second"),
                ],
                vec![
                    identity_delta(0, Some("private-first")),
                    identity_delta(0, Some("private-second")),
                ],
                vec![identity_complete(0, "valid-first"), identity_delta(1, None)],
                vec![
                    identity_complete(0, "valid-first"),
                    identity_complete(1, ""),
                ],
                vec![
                    identity_complete(0, "duplicate"),
                    identity_complete(1, "duplicate"),
                ],
            ];
            for after_done in [false, true] {
                for conflict in [
                    identity_delta(7, Some("private-second")),
                    identity_complete(7, "private-second"),
                ] {
                    let mut batch = vec![identity_complete(7, "private-first")];
                    if after_done {
                        batch.push(NormalizedEvent::Done);
                    }
                    batch.push(conflict);
                    cases.push(batch);
                }
            }
            if caller_tools {
                for invalid in [None, Some(""), Some(" \t")] {
                    cases.push(vec![
                        NormalizedEvent::ToolCallComplete {
                            call_index: 2,
                            id: String::new(),
                            name: "caller_tool".into(),
                            arguments_json: "{}".into(),
                        },
                        identity_complete(4, "valid-first"),
                        identity_delta(9, invalid),
                    ]);
                }
            }
            for mut batch in cases {
                batch.push(NormalizedEvent::Done);
                let driver = Arc::new(MockLlmDriver::new(vec![batch]));
                let executions = Arc::new(AtomicUsize::new(0));
                let approvals = Arc::new(AtomicUsize::new(0));
                let skills = Arc::new(NativeSkillRegistry::new());
                if parallel {
                    skills
                        .register(IdentityReadSkill {
                            calls: Arc::clone(&executions),
                        })
                        .await
                        .unwrap();
                } else {
                    skills
                        .register(SearchSkill {
                            calls: Arc::clone(&executions),
                        })
                        .await
                        .unwrap();
                }
                let observed = Arc::clone(&approvals);
                let gate: ToolApprovalGate = Arc::new(move |_| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        if parallel {
                            ToolApprovalResult::Allowed
                        } else {
                            ToolApprovalResult::Approved
                        }
                    })
                });
                let orchestrator = Orchestrator::from_driver(
                    LlmConfig {
                        parallel_tool_calls: Some(parallel),
                        ..LlmConfig::default()
                    },
                    Arc::new(McpRegistry::empty()),
                    skills,
                    driver.clone(),
                )
                .with_tool_approval_gate(gate)
                .with_resolved_turn(Arc::new(identity_turn(
                    "invalid-identity-run",
                    caller_tools,
                )));
                let events = orchestrator
                    .chat("identity fixture")
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await;
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                assert_eq!(approvals.load(Ordering::SeqCst), 0);
                assert_eq!(driver.requests().len(), 1);
                assert!(
                    matches!(events.last(), Some(NormalizedEvent::Error { code: Some(code), .. })
                    if code == "provider_stream_failed")
                );
                assert!(events.iter().all(|event| !matches!(
                    event,
                    NormalizedEvent::ToolCallComplete { .. }
                        | NormalizedEvent::ToolResult { .. }
                        | NormalizedEvent::ClientToolsRequested { .. }
                        | NormalizedEvent::Done
                )));
            }
        }
    }

    #[tokio::test]
    async fn native_identity_survives_blank_completion_through_approval_and_receipt() {
        use crate::uar::domain::policy::{PolicyResolutionInput, resolve_run_policy};
        use crate::uar::persistence::PersistenceLayer;
        use crate::uar::persistence::providers::memory::InMemoryProvider;
        use crate::uar::runtime::turn::{ResolvedTurn, TurnEnvironment};

        let id = " call-authentic ";
        let driver = Arc::new(MockLlmDriver::new(vec![
            vec![
                identity_delta(0, Some(id)),
                NormalizedEvent::ToolCallDelta {
                    call_index: 0,
                    id: None,
                    name: None,
                    arguments_delta: None,
                },
                identity_complete(0, ""),
                NormalizedEvent::Done,
            ],
            vec![
                NormalizedEvent::MessageDelta {
                    text: "complete".into(),
                },
                NormalizedEvent::Done,
            ],
        ]));
        let calls = Arc::new(AtomicUsize::new(0));
        let skills = Arc::new(NativeSkillRegistry::new());
        skills
            .register(SearchSkill {
                calls: Arc::clone(&calls),
            })
            .await
            .unwrap();
        let approvals = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&approvals);
        let gate: ToolApprovalGate = Arc::new(move |request| {
            captured.lock().unwrap().push((
                request.invocation.model_tool_call_id.clone(),
                request
                    .checkpoint_history
                    .clone()
                    .expect("protected approval history"),
            ));
            Box::pin(async { ToolApprovalResult::Approved })
        });
        let store: Arc<dyn PersistenceLayer> = Arc::new(InMemoryProvider::new());
        let turn = Arc::new(ResolvedTurn::new(
            crate::uar::defaults::default_agent(),
            resolve_run_policy(PolicyResolutionInput::default()),
            TurnEnvironment {
                run_id: "identity-run".into(),
                owner_id: "identity-owner".into(),
                session_id: "identity-session".into(),
            },
            LlmConfig::default(),
            Vec::new(),
        ));
        let orchestrator = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            Arc::clone(&skills),
            driver.clone(),
        )
        .with_resolved_turn(turn)
        .with_tool_approval_gate(Arc::clone(&gate))
        .with_canonical_receipt_store(Some(Arc::clone(&store)));
        let events = orchestrator
            .chat("identity fixture")
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, NormalizedEvent::Error { .. }))
        );
        let completions = events
            .iter()
            .filter_map(|event| match event {
                NormalizedEvent::ToolCallComplete {
                    call_index,
                    id,
                    name,
                    arguments_json,
                } => Some((
                    *call_index,
                    id.as_str(),
                    name.as_str(),
                    arguments_json.as_str(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            completions,
            vec![(0, id, "search_web", r#"{"query":"identity fixture"}"#)]
        );
        assert!(events.iter().any(|event| matches!(event,
            NormalizedEvent::ToolResult { id: result_id, success: true, .. } if result_id == id)));
        let pending_history = {
            let approvals = approvals.lock().unwrap();
            assert_eq!(approvals.len(), 1);
            assert_eq!(approvals[0].0, id);
            let pending = approvals[0]
                .1
                .iter()
                .flat_map(|message| message.tool_calls.iter().flatten())
                .collect::<Vec<_>>();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].id, id);
            approvals[0].1.clone()
        };
        let receipts = store
            .list_canonical_tool_receipts("identity-owner", "identity-run")
            .await
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].call_id, id);
        receipts[0].validate().unwrap();
        let results = events
            .iter()
            .filter_map(|event| match event {
                NormalizedEvent::ToolResult {
                    id: result_id,
                    content,
                    success,
                    ..
                } => Some((
                    result_id.as_str(),
                    serde_json::from_str::<serde_json::Value>(content).unwrap(),
                    *success,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            results,
            vec![(id, receipts[0].typed_value.clone().unwrap(), true)]
        );
        let requests = driver.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| message["role"] == "tool" && message["tool_call_id"] == id)
        );
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| message["role"] == "assistant"
                    && message["tool_calls"][0]["id"] == id)
        );
        let provider_result = requests[1]
            .messages
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(provider_result["content"].as_str().unwrap())
                .unwrap(),
            receipts[0].typed_value.clone().unwrap()
        );

        // Feed the exact protected checkpoint history through native recovery,
        // which must obtain fresh admission and retain the original call ID.
        let state = crate::uar::runtime::graph::GraphState {
            data: Default::default(),
            messages: pending_history
                .iter()
                .map(|message| serde_json::json!(message))
                .collect(),
            iteration: 0,
        };
        let authorization = crate::uar::runtime::checkpoint::raw_digest(&"identity-fixture-policy");
        let checkpoint = crate::uar::runtime::checkpoint::Checkpoint::new(
            "identity-run",
            "identity-session",
            "pending_tool_approval",
            &state,
            &authorization,
        );
        let history =
            crate::uar::runtime::checkpoint::history_from_checkpoint(&checkpoint).unwrap();
        let call = history
            .iter()
            .flat_map(|message| message.tool_calls.iter().flatten())
            .next()
            .unwrap()
            .clone();
        assert_eq!(call.id, id);
        let recovered_turn = Arc::new(ResolvedTurn::new(
            crate::uar::defaults::default_agent(),
            resolve_run_policy(PolicyResolutionInput::default()),
            TurnEnvironment {
                run_id: "recovered-identity-run".into(),
                owner_id: "identity-owner".into(),
                session_id: "identity-session".into(),
            },
            LlmConfig::default(),
            Vec::new(),
        ));
        let recovered = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            skills,
            Arc::new(MockLlmDriver::echo()),
        )
        .with_resolved_turn(recovered_turn)
        .with_tool_approval_gate(gate)
        .with_canonical_receipt_store(Some(Arc::clone(&store)));
        let (_, _, outcome) = recovered
            .execute_recovered_tool_call(&call, 0, history.clone())
            .await
            .unwrap();
        assert!(outcome.succeeded());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(approvals.lock().unwrap()[1].0, id);
        let receipts = store
            .list_canonical_tool_receipts("identity-owner", "recovered-identity-run")
            .await
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].call_id, id);
        receipts[0].validate().unwrap();
        for invalid in ["", " \t"] {
            let mut invalid_call = call.clone();
            invalid_call.id = invalid.into();
            assert!(
                recovered
                    .execute_recovered_tool_call(&invalid_call, 0, history.clone())
                    .await
                    .is_err()
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(approvals.lock().unwrap().len(), 2);
    }

    fn identity_fragment(index: usize, id: Option<&str>, arguments: &str) -> NormalizedEvent {
        NormalizedEvent::ToolCallDelta {
            call_index: index,
            id: id.map(str::to_owned),
            name: Some("search_web".into()),
            arguments_delta: Some(arguments.into()),
        }
    }

    fn identity_test_orchestrator(
        driver: Arc<dyn LlmDriver>,
        parallel: bool,
        caller_tools: bool,
    ) -> (Orchestrator, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let approvals = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&approvals);
        let gate: ToolApprovalGate = Arc::new(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { ToolApprovalResult::Allowed })
        });
        let orchestrator = Orchestrator::from_driver(
            LlmConfig {
                parallel_tool_calls: Some(parallel),
                ..LlmConfig::default()
            },
            Arc::new(McpRegistry::empty()),
            Arc::new(NativeSkillRegistry::new()),
            driver,
        )
        .with_tool_approval_gate(gate)
        .with_resolved_turn(Arc::new(identity_turn(
            "publication-identity-run",
            caller_tools,
        )));
        (orchestrator, calls, approvals)
    }

    #[derive(Debug, Default)]
    struct IdentityEofBarrier {
        entered: std::sync::atomic::AtomicBool,
        release: tokio::sync::Notify,
    }

    #[derive(Debug)]
    struct IdentityScriptDriver {
        turns: Mutex<std::collections::VecDeque<Vec<anyhow::Result<NormalizedEvent>>>>,
        requests: Mutex<Vec<LlmRequest>>,
        eof: Option<Arc<IdentityEofBarrier>>,
    }

    #[async_trait::async_trait]
    impl LlmDriver for IdentityScriptDriver {
        async fn stream(
            &self,
            request: LlmRequest,
        ) -> anyhow::Result<super::super::ExternalDriverStream> {
            let first = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request);
                requests.len() == 1
            };
            let events = self
                .turns
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted provider turn");
            let eof = if first { self.eof.clone() } else { None };
            Ok(Box::pin(async_stream::stream! {
                for event in events { yield event; }
                if let Some(eof) = eof {
                    eof.entered.store(true, Ordering::SeqCst);
                    eof.release.notified().await;
                }
            }))
        }
    }

    #[tokio::test]
    async fn native_identity_sparse_interleaved_publication_preserves_indexes_and_arguments() {
        for (parallel, caller_tools) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let finish = |index, id: &str, query: &str| NormalizedEvent::ToolCallComplete {
                call_index: index,
                id: id.into(),
                name: "search_web".into(),
                arguments_json: serde_json::json!({"query":query}).to_string(),
            };
            let driver = Arc::new(MockLlmDriver::new(vec![
                vec![
                    identity_fragment(9, Some(" \t"), ""),
                    identity_fragment(9, Some(" native-nine "), r#"{"query":"#),
                    identity_fragment(2, Some("native-two"), r#"{"query":"#),
                    identity_fragment(9, None, r#""nine""#),
                    identity_fragment(2, Some(""), r#""two""#),
                    identity_fragment(9, Some(" \t"), "}"),
                    identity_fragment(2, Some("native-two"), "}"),
                    finish(9, "", "nine"),
                    finish(2, " \t", "two"),
                    finish(9, " native-nine ", "nine"),
                    NormalizedEvent::Done,
                ],
                vec![NormalizedEvent::Done],
            ]));
            let (orchestrator, calls, approvals) =
                identity_test_orchestrator(driver.clone(), parallel, caller_tools);
            orchestrator
                .native_skills
                .register(IdentityReadSkill {
                    calls: Arc::clone(&calls),
                })
                .await
                .unwrap();
            let events = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                orchestrator
                    .chat("interleaved identity fixture")
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await
            })
            .await
            .expect("native identity stream completes");
            assert!(
                events
                    .iter()
                    .all(|event| !matches!(event, NormalizedEvent::Error { .. }))
            );
            let deltas = events
                .iter()
                .filter_map(|event| match event {
                    NormalizedEvent::ToolCallDelta {
                        call_index,
                        id,
                        arguments_delta,
                        ..
                    } => Some((*call_index, id.as_deref(), arguments_delta.as_deref())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if caller_tools {
                assert!(deltas.is_empty());
            } else {
                assert_eq!(
                    deltas,
                    vec![
                        (9, None, Some("")),
                        (9, Some(" native-nine "), Some(r#"{"query":"#)),
                        (2, Some("native-two"), Some(r#"{"query":"#)),
                        (9, Some(" native-nine "), Some(r#""nine""#)),
                        (2, Some("native-two"), Some(r#""two""#)),
                        (9, Some(" native-nine "), Some("}")),
                        (2, Some("native-two"), Some("}")),
                    ]
                );
            }
            let completions = events
                .iter()
                .enumerate()
                .filter_map(|(position, event)| match event {
                    NormalizedEvent::ToolCallComplete {
                        call_index,
                        id,
                        name,
                        arguments_json,
                    } => Some((
                        position,
                        *call_index,
                        id.as_str(),
                        name.as_str(),
                        arguments_json.as_str(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                completions
                    .iter()
                    .map(|(_, index, id, name, arguments)| (*index, *id, *name, *arguments))
                    .collect::<Vec<_>>(),
                vec![
                    (2, "native-two", "search_web", r#"{"query":"two"}"#),
                    (9, " native-nine ", "search_web", r#"{"query":"nine"}"#)
                ]
            );
            let results = events
                .iter()
                .enumerate()
                .filter_map(|(position, event)| match event {
                    NormalizedEvent::ToolResult { id, success, .. } => {
                        Some((position, id.as_str(), *success))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                results
                    .iter()
                    .map(|(_, id, success)| (*id, *success))
                    .collect::<Vec<_>>(),
                vec![("native-two", true), (" native-nine ", true)]
            );
            assert!(completions.last().unwrap().0 < results.first().unwrap().0);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(approvals.load(Ordering::SeqCst), 2);
            let requests = driver.requests();
            assert_eq!(requests.len(), 2);
            let assistant = requests[1]
                .messages
                .iter()
                .find(|message| message["tool_calls"].is_array())
                .unwrap();
            assert_eq!(
                assistant["tool_calls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|call| call["id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec!["native-two", " native-nine "]
            );
            assert_eq!(
                requests[1]
                    .messages
                    .iter()
                    .filter(|message| message["role"] == "tool")
                    .map(|message| message["tool_call_id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec!["native-two", " native-nine "]
            );
        }
    }

    #[tokio::test]
    async fn native_identity_completion_waits_for_terminal_eof_while_deltas_remain_live() {
        use futures::FutureExt;
        for caller_tools in [false, true] {
            let eof = Arc::new(IdentityEofBarrier::default());
            let driver = Arc::new(IdentityScriptDriver {
                turns: Mutex::new(std::collections::VecDeque::from([
                    vec![
                        Ok(NormalizedEvent::MessageDelta {
                            text: "working".into(),
                        }),
                        Ok(identity_delta(5, Some(" exact-live-id "))),
                        Ok(identity_complete(5, "")),
                        Ok(NormalizedEvent::Done),
                        Ok(NormalizedEvent::Custom {
                            source: "identity-fixture".into(),
                            event_name: "before_eof".into(),
                            payload: serde_json::Value::Null,
                        }),
                    ],
                    vec![Ok(NormalizedEvent::Done)],
                ])),
                requests: Mutex::new(Vec::new()),
                eof: Some(Arc::clone(&eof)),
            });
            let (orchestrator, calls, approvals) =
                identity_test_orchestrator(driver.clone(), false, caller_tools);
            orchestrator
                .native_skills
                .register(IdentityReadSkill {
                    calls: Arc::clone(&calls),
                })
                .await
                .unwrap();
            let stream = orchestrator
                .chat("terminal boundary fixture")
                .await
                .unwrap();
            futures::pin_mut!(stream);
            let mut events = Vec::new();
            loop {
                let event = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
                    .await
                    .expect("provider reaches EOF barrier")
                    .expect("barrier marker");
                let marker = matches!(&event, NormalizedEvent::Custom { event_name, .. } if event_name == "before_eof");
                events.push(event);
                if marker {
                    break;
                }
            }
            assert!(
                stream.next().now_or_never().is_none(),
                "completion cannot escape while EOF is pending"
            );
            assert!(eof.entered.load(Ordering::SeqCst));
            assert!(events.iter().any(
                |event| matches!(event, NormalizedEvent::MessageDelta { text } if text == "working")
            ));
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, NormalizedEvent::ToolCallDelta { .. }))
                    .count(),
                if caller_tools { 0 } else { 1 }
            );
            assert!(events.iter().all(|event| !matches!(
                event,
                NormalizedEvent::ToolCallComplete { .. }
                    | NormalizedEvent::ToolResult { .. }
                    | NormalizedEvent::Done
            )));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(approvals.load(Ordering::SeqCst), 0);
            eof.release.notify_one();
            events.extend(
                tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    stream.collect::<Vec<_>>(),
                )
                .await
                .expect("released stream completes"),
            );
            assert!(
                events
                    .iter()
                    .all(|event| !matches!(event, NormalizedEvent::Error { .. }))
            );
            assert_eq!(events.iter().filter(|event| matches!(event,
                NormalizedEvent::ToolCallComplete { call_index: 5, id, .. } if id == " exact-live-id ")).count(), 1);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(approvals.load(Ordering::SeqCst), 1);
            assert_eq!(driver.requests.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn native_identity_failed_or_incomplete_streams_discard_pending_completions() {
        for (caller_tools, completion_only) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            for (kind, terminal) in [
                ("normalized", false),
                ("normalized", true),
                ("typed", false),
                ("typed", true),
                ("eof", false),
            ] {
                let mut batch = if completion_only {
                    Vec::new()
                } else {
                    vec![Ok(identity_delta(3, Some("retained-private-id")))]
                };
                batch.push(Ok(identity_complete(3, "retained-private-id")));
                if terminal {
                    batch.push(Ok(NormalizedEvent::Done));
                }
                match kind {
                    "normalized" => batch.push(Ok(NormalizedEvent::Error {
                        message: "fixture provider failed".into(),
                        code: Some("fixture_stream_error".into()),
                    })),
                    "typed" => batch.push(Err(super::super::ProviderError::new(
                        None,
                        super::super::ProviderErrorKind::Stream,
                        None,
                        "fixture provider failed",
                    )
                    .into())),
                    _ => {}
                }
                let driver = Arc::new(IdentityScriptDriver {
                    turns: Mutex::new(std::collections::VecDeque::from([batch])),
                    requests: Mutex::new(Vec::new()),
                    eof: None,
                });
                let (orchestrator, calls, approvals) =
                    identity_test_orchestrator(driver.clone(), false, caller_tools);
                orchestrator
                    .native_skills
                    .register(IdentityReadSkill {
                        calls: Arc::clone(&calls),
                    })
                    .await
                    .unwrap();
                let events = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    orchestrator
                        .chat("failed identity fixture")
                        .await
                        .unwrap()
                        .collect::<Vec<_>>()
                        .await
                })
                .await
                .expect("failed stream terminates");
                let expected = match kind {
                    "normalized" => "fixture_stream_error",
                    "typed" => "provider_stream_failed",
                    _ => "provider_stream_incomplete",
                };
                assert!(
                    matches!(events.last(), Some(NormalizedEvent::Error { code: Some(code), .. }) if code == expected)
                );
                assert!(events.iter().all(|event| !matches!(
                    event,
                    NormalizedEvent::ToolCallComplete { .. }
                        | NormalizedEvent::ToolResult { .. }
                        | NormalizedEvent::ClientToolsRequested { .. }
                        | NormalizedEvent::Done
                )));
                let observations = events
                    .iter()
                    .filter_map(|event| match event {
                        NormalizedEvent::ToolCallDelta {
                            call_index: 3,
                            id,
                            name,
                            arguments_delta,
                        } => Some((id.as_deref(), name.as_deref(), arguments_delta.as_deref())),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    observations,
                    if caller_tools {
                        Vec::new()
                    } else {
                        vec![(
                            Some("retained-private-id"),
                            Some("search_web"),
                            Some(r#"{"query":"identity fixture"}"#),
                        )]
                    },
                    "native partial observation is complete once, while caller metadata stays private"
                );
                assert_eq!(calls.load(Ordering::SeqCst), 0);
                assert_eq!(approvals.load(Ordering::SeqCst), 0);
                assert_eq!(driver.requests.lock().unwrap().len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn native_identity_caller_choice_and_schema_fail_before_native_publication() {
        for (choice, arguments, expected) in [
            (
                Some(super::super::ToolChoice::Required),
                None,
                "client_tool_choice_not_honored",
            ),
            (
                Some(super::super::ToolChoice::Auto),
                Some("[]"),
                "invalid_client_tool_arguments",
            ),
        ] {
            let mut batch = vec![identity_complete(8, "native-valid")];
            if let Some(arguments) = arguments {
                batch.push(NormalizedEvent::ToolCallComplete {
                    call_index: 3,
                    id: String::new(),
                    name: "caller_tool".into(),
                    arguments_json: arguments.into(),
                });
            }
            batch.push(NormalizedEvent::Done);
            let driver = Arc::new(MockLlmDriver::new(vec![batch]));
            let (mut orchestrator, calls, approvals) =
                identity_test_orchestrator(driver.clone(), true, true);
            let turn = identity_turn("caller-validation-identity-run", true);
            let mut caller = turn.client_tools().unwrap().clone();
            caller.tool_choice = choice;
            caller.validate().unwrap();
            orchestrator =
                orchestrator.with_resolved_turn(Arc::new(turn.with_client_tools(Some(caller))));
            orchestrator
                .native_skills
                .register(IdentityReadSkill {
                    calls: Arc::clone(&calls),
                })
                .await
                .unwrap();
            let events = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                orchestrator
                    .chat("caller validation fixture")
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await
            })
            .await
            .expect("caller validation terminates");
            assert!(
                matches!(events.last(), Some(NormalizedEvent::Error { code: Some(code), .. }) if code == expected)
            );
            assert!(events.iter().all(|event| !matches!(
                event,
                NormalizedEvent::ToolCallDelta { .. }
                    | NormalizedEvent::ToolCallComplete { .. }
                    | NormalizedEvent::ToolResult { .. }
                    | NormalizedEvent::ClientToolsRequested { .. }
                    | NormalizedEvent::Done
            )));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(approvals.load(Ordering::SeqCst), 0);
            assert_eq!(driver.requests().len(), 1);
        }
    }

    #[tokio::test]
    async fn native_identity_uncompleted_valid_delta_does_not_invent_completion() {
        for caller_tools in [false, true] {
            let driver = Arc::new(MockLlmDriver::new(vec![vec![
                identity_delta(4, Some("valid-delta")),
                NormalizedEvent::Done,
            ]]));
            let (orchestrator, calls, approvals) =
                identity_test_orchestrator(driver.clone(), false, caller_tools);
            orchestrator
                .native_skills
                .register(IdentityReadSkill {
                    calls: Arc::clone(&calls),
                })
                .await
                .unwrap();
            let events = orchestrator
                .chat("incomplete call fixture")
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
            assert!(matches!(events.last(), Some(NormalizedEvent::Done)));
            assert!(events.iter().all(|event| !matches!(
                event,
                NormalizedEvent::ToolCallComplete { .. }
                    | NormalizedEvent::ToolResult { .. }
                    | NormalizedEvent::ClientToolsRequested { .. }
                    | NormalizedEvent::Error { .. }
            )));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(approvals.load(Ordering::SeqCst), 0);
            assert_eq!(driver.requests().len(), 1);
        }
    }

    #[test]
    fn resolved_provider_identity_survives_bare_model_for_explicit_base_url() {
        let config = LlmConfig {
            model: "custom-claude-alias".to_string(),
            resolved_provider_id: Some("anthropic".to_string()),
            base_url: Some("https://anthropic-proxy.example/v1/messages".to_string()),
            ..LlmConfig::default()
        };
        let (inferred, _) = super::super::registry::split_model_string_pub(&config.model);
        assert_ne!(inferred, "anthropic");
        assert_eq!(config.resolved_provider_id.as_deref(), Some("anthropic"));
    }

    #[test]
    fn cross_provider_fallback_does_not_reuse_primary_provider_identity() {
        let primary = LlmConfig {
            model: "custom-claude-alias".to_string(),
            resolved_provider_id: Some("anthropic".to_string()),
            base_url: Some("https://anthropic-proxy.example".to_string()),
            ..LlmConfig::default()
        };
        let fallback = FallbackModel {
            model: "openai/gpt-5.6".to_string(),
            api_key: Some("fallback-key".to_string()),
            base_url: Some("https://openai-proxy.example/v1".to_string()),
        };

        let resolved = Orchestrator::fallback_llm_config(&primary, &fallback);
        assert_eq!(resolved.model, "openai/gpt-5.6");
        assert_eq!(resolved.resolved_provider_id, None);
        assert_eq!(
            super::super::registry::split_model_string_pub(&resolved.model).0,
            "openai"
        );
    }

    #[async_trait::async_trait]
    impl NativeSkill for RenderSkill {
        fn name(&self) -> &str {
            "a2ui_render"
        }
        fn description(&self) -> &str {
            "Render an A2UI surface"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"messages":{"type":"array"}}})
        }
        async fn execute(&self, _: serde_json::Value) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({"ok": true}))
        }
    }

    #[async_trait::async_trait]
    impl NativeSkill for SearchSkill {
        fn name(&self) -> &str {
            "search_web"
        }

        fn description(&self) -> &str {
            "Searches the web fixture"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "query": { "type": "string" } }
            })
        }

        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<serde_json::Value> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({"result": args["query"]}))
        }
    }

    #[async_trait::async_trait]
    impl NativeSkill for LargeResultSkill {
        fn name(&self) -> &str {
            "large_result"
        }

        fn description(&self) -> &str {
            "Returns a large deterministic result"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _: serde_json::Value) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({"payload": "x".repeat(20_000)}))
        }
    }

    #[tokio::test]
    async fn direct_tool_preserves_canonical_value_before_display_truncation() {
        use crate::uar::domain::policy::{PolicyResolutionInput, resolve_run_policy};
        use crate::uar::persistence::PersistenceLayer;
        use crate::uar::persistence::providers::memory::InMemoryProvider;
        use crate::uar::runtime::context::truncate::TruncationPolicy;
        use crate::uar::runtime::turn::{ResolvedTurn, TurnEnvironment};

        let native_skills = Arc::new(NativeSkillRegistry::new());
        native_skills.register(LargeResultSkill).await.unwrap();
        let store: Arc<dyn PersistenceLayer> = Arc::new(InMemoryProvider::new());
        let turn = Arc::new(ResolvedTurn::new(
            crate::uar::defaults::default_agent(),
            resolve_run_policy(PolicyResolutionInput::default()),
            TurnEnvironment {
                run_id: "receipt-run".to_owned(),
                owner_id: "receipt-owner".to_owned(),
                session_id: "receipt-session".to_owned(),
            },
            LlmConfig::default(),
            Vec::new(),
        ));
        let orchestrator = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            native_skills,
            Arc::new(MockLlmDriver::echo()),
        )
        .with_resolved_turn(turn)
        .with_canonical_receipt_store(Some(Arc::clone(&store)));

        let descriptor = orchestrator
            .assembled_descriptors()
            .await
            .unwrap()
            .get("large_result")
            .unwrap()
            .clone();
        let admitted = orchestrator
            .prepare_and_admit_tool(
                "large-call".to_string(),
                &descriptor,
                serde_json::json!({}),
                0,
            )
            .await
            .unwrap();
        let (canonical, displayed, success) = orchestrator
            .execute_direct_tool(1, &admitted, TruncationPolicy::Bytes(256))
            .await
            .unwrap();
        assert!(success.succeeded());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&canonical).unwrap(),
            serde_json::json!({"payload": "x".repeat(20_000)})
        );
        assert!(displayed.len() <= 256);
        assert!(
            displayed.starts_with(crate::uar::runtime::context::truncate::WARNING_HEADER_PREFIX)
        );
        let receipts = store
            .list_canonical_tool_receipts("receipt-owner", "receipt-run")
            .await
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(
            receipts[0].typed_value,
            Some(serde_json::json!({"payload": "x".repeat(20_000)}))
        );
    }

    #[tokio::test]
    async fn from_driver_uses_host_supplied_driver() {
        let driver = Arc::new(MockLlmDriver::echo());
        let orchestrator = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            Arc::new(NativeSkillRegistry::new()),
            driver.clone(),
        );

        let response = orchestrator
            .chat_non_streaming(vec![Message {
                role: MessageRole::User,
                content: MessageContent::text("hello"),
                tool_call_id: None,
                tool_calls: None,
            }])
            .await
            .unwrap();

        assert_eq!(response, "Hello from mock!");
        assert_eq!(driver.call_count(), 1);
    }

    #[tokio::test]
    async fn captured_destination_admits_streaming_and_non_streaming_with_bare_wire_alias() {
        use crate::llm::router::{DestinationAdmission, DestinationScope};

        let driver = Arc::new(MockLlmDriver::echo());
        let orchestrator = Orchestrator::from_driver(
            LlmConfig {
                model: "gpt-4o".into(),
                resolved_provider_id: Some("openai".into()),
                ..LlmConfig::default()
            },
            Arc::new(McpRegistry::empty()),
            Arc::new(NativeSkillRegistry::new()),
            driver.clone(),
        )
        .with_primary_destination("openai/gpt-4o")
        .with_destination_admission(Arc::new(DestinationAdmission::without_registry(
            DestinationScope::Exact {
                primary: "openai/gpt-4o".into(),
            },
            Default::default(),
        )));

        let stream = orchestrator.chat("hello").await.expect("start stream");
        let events = stream.collect::<Vec<_>>().await;
        assert!(events.iter().all(|event| !matches!(event, NormalizedEvent::Error { .. })));
        assert!(events.iter().any(|event| matches!(event,
            NormalizedEvent::MessageDelta { text } if text == "Hello from mock!")));
        assert_eq!(driver.call_count(), 1);

        let response = orchestrator
            .chat_non_streaming(vec![Message {
                role: MessageRole::User,
                content: MessageContent::text("hello"),
                tool_call_id: None,
                tool_calls: None,
            }])
            .await
            .expect("non-streaming request uses the same captured route");
        assert_eq!(response, "Hello from mock!");
        assert_eq!(driver.call_count(), 2);
        assert_eq!(orchestrator.llm_config.model, "gpt-4o");
    }

    #[tokio::test]
    async fn declares_registered_native_skills_to_the_model() {
        let driver = Arc::new(MockLlmDriver::echo());
        let native_skills = Arc::new(NativeSkillRegistry::new());
        native_skills
            .register(RenderSkill)
            .await
            .expect("render descriptor registers");
        let orchestrator = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            native_skills,
            driver.clone(),
        );

        let stream = orchestrator.chat("render a card").await.unwrap();
        futures::pin_mut!(stream);
        while stream.next().await.is_some() {}

        let requests = driver.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].tools.len(), 1);
        assert_eq!(requests[0].tools[0]["function"]["name"], "a2ui_render");
    }

    #[tokio::test]
    async fn applies_cache_strategy_to_policy_bearing_requests_only_when_configured() {
        let enabled_driver = Arc::new(MockLlmDriver::echo());
        let enabled = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            Arc::new(NativeSkillRegistry::new()),
            enabled_driver.clone(),
        )
        .with_cache_strategy(Some(CacheStrategy::default()));
        let stream = enabled.chat("cache this").await.unwrap();
        futures::pin_mut!(stream);
        while stream.next().await.is_some() {}

        let disabled_driver = Arc::new(MockLlmDriver::echo());
        let disabled = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            Arc::new(NativeSkillRegistry::new()),
            disabled_driver.clone(),
        );
        let stream = disabled.chat("do not cache this").await.unwrap();
        futures::pin_mut!(stream);
        while stream.next().await.is_some() {}

        assert!(enabled_driver.requests()[0].cache_strategy.is_some());
        assert!(disabled_driver.requests()[0].cache_strategy.is_none());
    }

    #[tokio::test]
    async fn cache_strategy_is_preserved_across_tool_loop_iterations() {
        let driver = Arc::new(MockLlmDriver::new(vec![
            vec![
                NormalizedEvent::ToolCallDelta {
                    call_index: 0,
                    id: Some("call-1".into()),
                    name: Some("a2ui_render".into()),
                    arguments_delta: Some("{}".into()),
                },
                NormalizedEvent::ToolCallComplete {
                    call_index: 0,
                    id: "call-1".into(),
                    name: "a2ui_render".into(),
                    arguments_json: "{}".into(),
                },
                NormalizedEvent::Done,
            ],
            vec![
                NormalizedEvent::MessageDelta {
                    text: "complete".into(),
                },
                NormalizedEvent::Done,
            ],
        ]));
        let native_skills = Arc::new(NativeSkillRegistry::new());
        native_skills
            .register(RenderSkill)
            .await
            .expect("render descriptor registers");
        let orchestrator = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            native_skills,
            driver.clone(),
        )
        .with_cache_strategy(Some(CacheStrategy::default()));

        let stream = orchestrator.chat("render").await.expect("chat stream");
        futures::pin_mut!(stream);
        while stream.next().await.is_some() {}

        let requests = driver.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| request.cache_strategy.is_some())
        );
    }

    #[tokio::test]
    async fn governance_bypassed_executes_tool_without_approval_or_denial_events() {
        let driver = Arc::new(MockLlmDriver::new(vec![
            vec![
                NormalizedEvent::ToolCallDelta {
                    call_index: 0,
                    id: Some("search-call".into()),
                    name: Some("search_web".into()),
                    arguments_delta: Some(r#"{"query":"loopback governance"}"#.into()),
                },
                NormalizedEvent::ToolCallComplete {
                    call_index: 0,
                    id: "search-call".into(),
                    name: "search_web".into(),
                    arguments_json: r#"{"query":"loopback governance"}"#.into(),
                },
                NormalizedEvent::Done,
            ],
            vec![
                NormalizedEvent::MessageDelta {
                    text: "search complete".into(),
                },
                NormalizedEvent::Done,
            ],
        ]));
        let calls = Arc::new(AtomicUsize::new(0));
        let native_skills = Arc::new(NativeSkillRegistry::new());
        native_skills
            .register(SearchSkill {
                calls: Arc::clone(&calls),
            })
            .await
            .expect("search descriptor registers");
        let gate: ToolApprovalGate =
            Arc::new(|_| Box::pin(async { ToolApprovalResult::GovernanceBypassed }));
        let orchestrator = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            native_skills,
            driver,
        )
        .with_tool_approval_gate(gate);

        let stream = orchestrator.chat("search").await.expect("chat stream");
        let events = stream.collect::<Vec<_>>().await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(events.iter().any(|event| matches!(
            event,
            NormalizedEvent::ToolResult {
                name,
                success: true,
                ..
            } if name == "search_web"
        )));
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, NormalizedEvent::ToolResult { success: false, .. }))
        );
    }

    // Supplemental synthetic-stream regression: registry admission, fallback
    // preparation, reduction and the emitted attempt manifest use production
    // orchestration; the drivers only capture requests and supply stream events.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "Keep the E8 orchestration cases and captured dispatch assertions together"
    )]
    async fn fallback_stream_reserves_destination_output_before_fitting_history() {
        use crate::llm::registry::{
            ModelConfig, ProtocolSetting, ProviderConfig, ProviderRegistry,
        };
        use crate::llm::router::{DestinationAdmission, DestinationScope};
        use crate::uar::runtime::context::token_service::TokenService;
        use crate::uar::settings::resilience_policy::ResiliencePolicy;
        use std::collections::BTreeSet;

        for (caller_cap, long_history, live_admission, exact_preparation, expected_cap) in [
            (Some(16_384), false, true, false, 2_048),
            (Some(4_096), true, true, false, 2_048),
            (Some(1_024), true, true, false, 1_024),
            (None, false, true, false, 2_048),
            (Some(4_096), false, false, false, 4_096),
            (Some(16_384), false, true, true, 2_048),
        ] {
            let primary_model = "e8-primary/model";
            let fallback_model = "e8-fallback/model";
            let registry = Arc::new(ProviderRegistry::new());
            for (provider, window, maximum) in [
                ("e8-primary", 32_768, 16_384),
                ("e8-fallback", 8_192, 2_048),
            ] {
                registry
                    .register(ProviderConfig {
                        id: provider.into(),
                        display_name: provider.into(),
                        base_url: "http://e8-fixture.invalid/v1".into(),
                        api_key: None,
                        protocol: ProtocolSetting::Auto,
                        default_model: Some("model".into()),
                        models: vec![ModelConfig {
                            id: "model".into(),
                            pricing_identity: None,
                            execution_profile: None,
                            display_name: None,
                            context_window: Some(window),
                            supports_vision: false,
                            supports_tools: true,
                            supports_reasoning: false,
                            supports_structured_output: true,
                            supports_streaming: true,
                            max_output_tokens: Some(maximum),
                            enabled: true,
                        }],
                        enabled: true,
                    })
                    .await
                    .expect("E8 destination registers");
            }
            let optional = if long_history {
                "optional ".repeat(4_600)
            } else {
                "short optional history".into()
            };
            let history_json = serde_json::json!([
                {"role":"system","content":"pinned E8 policy"},
                {"role":"user","content":optional},
                {"role":"assistant","content":"","tool_calls":[{
                    "id":"prior-call","type":"function","function":{
                        "name":"prior_tool","arguments":"{}"
                    }
                }]},
                {"role":"tool","tool_call_id":"prior-call","content":"protected prior result"},
                {"role":"user","content":"continue from the retained history"}
            ]);
            let history: Vec<Message> = serde_json::from_value(history_json.clone()).unwrap();
            if long_history && caller_cap == Some(4_096) {
                let tokens = TokenService::count_messages(fallback_model, &history);
                assert!(
                    tokens > 4_096 && tokens < 6_144,
                    "fixture must expose unnecessary displacement under the old reserve: {tokens}"
                );
            }
            let turn = identity_turn("e8-output-order", true);
            let mut input = turn.client_tools().unwrap().clone();
            input.tools.clear();
            input.tool_choice = None;
            input.output_token_cap = caller_cap;
            let primary = Arc::new(FailingDriver::default());
            let fallback = Arc::new(MockLlmDriver::echo());
            let mut orchestrator = Orchestrator::from_driver(
                LlmConfig {
                    model: primary_model.into(),
                    resolved_provider_id: Some("e8-primary".into()),
                    ..LlmConfig::default()
                },
                Arc::new(McpRegistry::empty()),
                Arc::new(NativeSkillRegistry::new()),
                primary.clone(),
            )
            .with_resolved_turn(Arc::new(
                turn.with_client_tools(Some(input))
                    .with_output_token_cap(caller_cap),
            ))
            .with_failovers(
                vec![(fallback_model.into(), fallback.clone())],
                FailoverConfig {
                    enabled: true,
                    ..FailoverConfig::default()
                },
            )
            .with_fallback_context_windows(BTreeMap::from([(fallback_model.into(), 8_192)]))
            .with_cache_strategy(Some(CacheStrategy::default()))
            .with_resilience_policy(ResiliencePolicy {
                retries_enabled: false,
                ..ResiliencePolicy::default()
            });
            let exact_settings = serde_json::json!({
                "temperature": 0.25,
                "response_format": {"type":"json_schema","json_schema":{
                    "name":"e8_result","strict":true,
                    "schema":{"type":"object","properties":{"ok":{"type":"boolean"}},
                        "required":["ok"],"additionalProperties":false}
                }}
            });
            let mut expected_contract = None;
            if exact_preparation {
                use crate::llm::prompt_dialect::TemplateDestination;
                use crate::llm::{EndpointRequestProfile, EndpointRequestTransform};
                use crate::uar::runtime::context::budget::RequestBudgetContract;
                use crate::uar::runtime::prompt::{
                    Authority, PromptFragment, PromptRole, PromptSection, PromptTemplateLayout,
                    PromptTemplateProfile, PromptTemplateSelector, Retention,
                };

                let mut profiles = Vec::new();
                for (provider, window, output) in [
                    ("e8-primary", 32_768, 16_384),
                    ("e8-fallback", 8_192, 2_048),
                ] {
                    let model = format!("{provider}/model");
                    let mut contract =
                        RequestBudgetContract::synthetic_exact("http://e8-fixture.invalid/v1");
                    contract.destination_model = model.clone();
                    contract.limits.context_tokens = window;
                    contract.limits.independent_input_tokens = None;
                    contract.limits.output_tokens = output;
                    if provider == "e8-primary" {
                        // The source carries the primary's larger capacity.
                        // Admitting it against the fallback before installing
                        // that fallback's own contract would falsely refuse.
                        orchestrator = orchestrator.with_request_budget_contract(contract.clone());
                    } else {
                        expected_contract = Some(contract.clone());
                    }
                    profiles.push(DestinationRequestPreparation {
                        destination: TemplateDestination {
                            provider_id: provider.into(),
                            endpoint_kind: "fixture-chat".into(),
                            model_id: "model".into(),
                            model_revision: "e8-v1".into(),
                            verified_family_revision: None,
                            generic_contract_eligible: false,
                        },
                        template: PromptTemplateProfile {
                            id: model.clone(),
                            revision: "e8-v1".into(),
                            selector: PromptTemplateSelector::Exact {
                                provider_id: provider.into(),
                                endpoint_kind: "fixture-chat".into(),
                                model_id: "model".into(),
                                model_revision: "e8-v1".into(),
                            },
                            layout: PromptTemplateLayout::Plain,
                            required_slots: vec![PromptSection::HostInstructions],
                            supported_roles: vec![PromptRole::System],
                            wire_contract_id: "e8-wire-v1".into(),
                        },
                        request_profile: EndpointRequestProfile {
                            profile_id: model.clone(),
                            profile_revision: "e8-v1".into(),
                            provider_id: provider.into(),
                            endpoint_kind: "fixture-chat".into(),
                            endpoint_fingerprint: contract.destination_endpoint_fingerprint.clone(),
                            qualified_model: model.clone(),
                            wire_model: model,
                            model_revision: "e8-v1".into(),
                            settings_revision: "e8-v1".into(),
                            transform: EndpointRequestTransform::OpenAiCompatibleChatV1,
                            allowed_request_fields: vec![
                                "model".into(),
                                "messages".into(),
                                "temperature".into(),
                                "response_format".into(),
                                "max_completion_tokens".into(),
                                "stream".into(),
                            ],
                            output_ceiling: Some(contract.output_ceiling),
                        },
                        budget_contract: contract,
                        exact_settings: Some(exact_settings.clone()),
                        compatible_continuity: Vec::new(),
                    });
                }
                orchestrator = orchestrator.with_destination_preparations(
                    Arc::new(
                        DestinationRequestPreparations::new(profiles)
                            .expect("E8 exact destination contracts validate"),
                    ),
                    history.clone(),
                    vec![PromptFragment::new(
                        "e8-host",
                        PromptSection::HostInstructions,
                        "e8-fixture",
                        Authority::Policy,
                        PromptRole::System,
                        Retention::Session,
                        "pinned E8 policy",
                    )],
                );
            }
            if live_admission {
                orchestrator =
                    orchestrator.with_destination_admission(Arc::new(DestinationAdmission::new(
                        DestinationScope::PrimaryWithFallbacks {
                            primary: primary_model.into(),
                            fallbacks: BTreeSet::from([fallback_model.into()]),
                        },
                        BTreeSet::new(),
                        registry,
                    )));
            }
            let events = orchestrator
                .chat_with_history(history)
                .await
                .expect("E8 fallback stream starts")
                .collect::<Vec<_>>()
                .await;
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, NormalizedEvent::Error { .. })),
                "fallback should dispatch: {events:?}"
            );
            assert_eq!(primary.requests.lock().unwrap().len(), 1);
            let requests = fallback.requests();
            assert_eq!(
                requests.len(),
                1,
                "captured fallback must receive the request"
            );
            let request = &requests[0];
            assert_eq!(request.output_token_cap, Some(expected_cap));
            assert_eq!(
                serde_json::Value::Array(request.messages.clone()),
                history_json,
                "both optional history and the pinned system/tool group must survive"
            );
            assert!(request.cache_strategy.is_some());
            assert_eq!(request.budget_contract, expected_contract);
            if exact_preparation {
                assert_eq!(
                    request.extra_params.as_ref(),
                    Some(&exact_settings),
                    "destination settings and response schema survive exact preparation"
                );
            }
            let manifest = events
                .iter()
                .find_map(|event| match event {
                    NormalizedEvent::Custom {
                        source,
                        event_name,
                        payload,
                    } if source == "uar.request"
                        && event_name == "attempt_manifest"
                        && payload["destination_model"] == fallback_model =>
                    {
                        Some(payload)
                    }
                    _ => None,
                })
                .expect("fallback attempt manifest is emitted");
            if exact_preparation {
                assert!(
                    manifest.get("context_fit").is_none(),
                    "exact destinations must bypass estimated fitting"
                );
                assert_eq!(manifest["budgeting"]["contract_present"], true);
                continue;
            }
            assert_eq!(
                manifest["context_fit"]["reserved_output_tokens"],
                expected_cap
            );
            assert_eq!(
                manifest["context_fit"]["input_allowance"],
                8_192 - expected_cap
            );
            assert_eq!(manifest["context_fit"]["counting"], "estimated");
            assert_eq!(manifest["context_fit"]["messages_removed"], 0);
            assert_eq!(manifest["context_fit"]["displaced"], false);
            assert_eq!(manifest["budgeting"]["fit_guarantee"], false);
        }
    }

    #[tokio::test]
    async fn cache_strategy_is_preserved_on_failover_request() {
        let primary = Arc::new(FailingDriver::default());
        let fallback = Arc::new(MockLlmDriver::echo());
        let mut failover = FailoverConfig::default();
        failover.enabled = true;
        let orchestrator = Orchestrator::from_driver(
            LlmConfig::default(),
            Arc::new(McpRegistry::empty()),
            Arc::new(NativeSkillRegistry::new()),
            primary.clone(),
        )
        .with_failover(fallback.clone(), failover)
        .with_cache_strategy(Some(CacheStrategy::default()));

        let stream = orchestrator.chat("fail over").await.expect("chat stream");
        futures::pin_mut!(stream);
        while stream.next().await.is_some() {}

        assert!(
            primary.requests.lock().expect("primary requests")[0]
                .cache_strategy
                .is_some()
        );
        assert!(fallback.requests()[0].cache_strategy.is_some());
    }
}
