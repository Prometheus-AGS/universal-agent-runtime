//! Provider management API routes.
//!
//! RESTful endpoints for managing LLM provider configurations.

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;

use crate::llm::registry::{ModelConfig, ProviderConfig, ProviderRegistry, enrich_provider_config,
    prepare_provider_update};
use crate::llm::{LlmDriver, LlmRequest};
use crate::uar::security::credentials::{CredentialScope, ProviderService};
use crate::uar::settings::manager::SettingsManager;

/// Shared state for provider routes: in-memory registry plus optional settings DB sync.
#[derive(Clone, Debug)]
pub struct ProviderApiState {
    pub registry: Arc<ProviderRegistry>,
    pub settings_manager: Option<Arc<SettingsManager>>,
    pub provider_service: Option<Arc<ProviderService>>,
    pub admin_auth_required: bool,
    pub admin_key: Option<secrecy::SecretString>,
}

/// Build the providers API router.
///
/// Mounted at `/api/uar/providers`.
pub fn build_router(state: ProviderApiState) -> Router<ProviderApiState> {
    Router::new()
        .route("/", get(list_providers).post(create_provider))
        .route("/enabled", get(list_enabled_providers))
        .route("/health", get(provider_health))
        .route(
            "/{id}",
            get(get_provider)
                .put(update_provider)
                .delete(delete_provider),
        )
        .route("/{id}/models", get(list_models))
        .route("/{id}/test", post(test_provider))
        .route("/{id}/default", post(set_default))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            provider_admin_boundary,
        ))
}

async fn provider_admin_boundary(
    State(state): State<ProviderApiState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if !state.admin_auth_required {
        return next.run(request).await;
    }
    let supplied = request
        .headers()
        .get("x-uar-admin-key")
        .and_then(|value| value.to_str().ok());
    if crate::config::secret_value_matches(&state.admin_key, supplied) {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: "Provider administration requires valid admin authority".to_string(),
        }),
    )
        .into_response()
}

async fn persist_provider_config(
    state: &ProviderApiState,
    cfg: &ProviderConfig,
    new_credential: bool,
) -> Result<(), String> {
    // `new_credential` distinguishes a key the operator SENT in this request
    // from one the update path carried over from the existing registration.
    // Only an operator-sent key requires the protected store; a carried-over
    // key on a store-less deployment persists via row preservation below.
    if new_credential && let Some(api_key) = cfg.api_key.as_deref() {
        let service = state
            .provider_service
            .as_ref()
            .ok_or_else(|| "Protected provider credential storage is unavailable".to_string())?;
        if api_key.trim().is_empty() {
            service
                .store()
                .delete(CredentialScope::System, "system", &cfg.id)
                .await
                .map_err(|error| error.to_string())?;
        } else {
            crate::uar::settings::manager::store_system_provider_credential(
                service.as_ref(),
                &cfg.id,
                api_key,
                true,
            )
            .await
            .map_err(|error| error.to_string())?;
        }
    }
    if let Some(m) = state.settings_manager.as_ref() {
        // Without the protected store, an existing row key is the only durable
        // credential — preserve it across keyless mutations.
        m.upsert_provider_config(cfg, state.provider_service.is_none())
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// =============================================================================
// HANDLERS
// =============================================================================

/// List all registered providers.
async fn list_providers(State(state): State<ProviderApiState>) -> Json<ProvidersResponse> {
    let providers = state.registry.list().await;
    let default_id = state.registry.default_id().await;
    let mut views = Vec::with_capacity(providers.len());
    for provider in providers {
        views.push(provider_view(&state, provider).await);
    }
    Json(ProvidersResponse {
        providers: views,
        default_id,
    })
}

/// List only provider/model routes UAR may use for inference.
async fn list_enabled_providers(State(state): State<ProviderApiState>) -> Json<ProvidersResponse> {
    let providers = state
        .registry
        .list()
        .await
        .into_iter()
        .filter(|provider| provider.enabled)
        .map(|mut provider| {
            provider.models.retain(|model| model.enabled);
            provider
        })
        .collect::<Vec<_>>();
    let mut views = Vec::with_capacity(providers.len());
    for provider in providers {
        views.push(provider_view(&state, provider).await);
    }
    let default_id = state.registry.default_id().await;
    Json(ProvidersResponse {
        providers: views,
        default_id,
    })
}

/// Provider health snapshot (CH-03): current failover-cooldown state per
/// provider, for Runtime Console surfacing.
async fn provider_health(State(state): State<ProviderApiState>) -> Json<ProviderHealthResponse> {
    let providers = state
        .registry
        .health()
        .snapshot()
        .await
        .into_iter()
        .map(|(id, s)| {
            (
                id,
                ProviderHealthEntry {
                    healthy: s.healthy,
                    consecutive_errors: s.consecutive_errors,
                    cooldown_remaining_secs: s.cooldown_remaining_secs,
                },
            )
        })
        .collect();
    Json(ProviderHealthResponse { providers })
}

/// Get a single provider by ID.
async fn get_provider(
    State(state): State<ProviderApiState>,
    Path(id): Path<String>,
) -> Result<Json<ProviderView>, StatusCode> {
    let provider = state.registry.get(&id).await.ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(provider_view(&state, provider).await))
}

/// Create/register a new provider.
async fn create_provider(
    State(state): State<ProviderApiState>,
    Json(config): Json<ProviderConfig>,
) -> Result<(StatusCode, Json<ProviderView>), (StatusCode, Json<ErrorResponse>)> {
    let _administration = state.registry.administration_guard().await;
    if state.registry.get(&config.id).await.is_some() {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: format!("Provider '{}' already exists", config.id),
            }),
        ));
    }

    let id = config.id.clone();
    state
        .registry
        .register_custom_provider(config)
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: e.to_string(),
                }),
            )
        })?;

    let response = state.registry.get(&id).await.ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "Provider missing after registration".to_string(),
        }),
    ))?;

    if let Err(reason) = persist_provider_config(&state, &response, response.api_key.is_some()).await {
        let _ = state.registry.remove(&id).await;
        return Err(provider_persist_error(&response.id, &reason));
    }

    Ok((
        StatusCode::CREATED,
        Json(provider_view(&state, response).await),
    ))
}

/// Map a persistence failure to an explicit, logged API error. A key-bearing
/// mutation without the protected credential store is a deployment
/// capability problem (503 + stable code), not a generic 500; the real reason
/// is always logged and surfaced (it contains no secrets).
fn provider_persist_error(id: &str, reason: &str) -> (StatusCode, Json<ErrorResponse>) {
    tracing::error!(provider = %id, error = %reason, "Provider settings persist failed");
    if reason.contains("credential storage is unavailable") {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: format!(
                    "credential_storage_unavailable: {reason} (set CREDENTIAL_ENCRYPTION_KEY or omit api_key)"
                ),
            }),
        )
    } else {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: format!("provider_persist_failed: {reason}"),
            }),
        )
    }
}

/// Update an existing provider.
async fn update_provider(
    State(state): State<ProviderApiState>,
    Path(id): Path<String>,
    Json(mut config): Json<ProviderConfig>,
) -> Result<Json<ProviderView>, (StatusCode, Json<ErrorResponse>)> {
    let _administration = state.registry.administration_guard().await;
    config.id = id;
    let existing = state.registry.get(&config.id).await.ok_or((StatusCode::NOT_FOUND,
        Json(ErrorResponse { error: "Provider not found".into() })))?;
    // Enrichment fills a missing key from the environment. The operator did not send that
    // key, so it must not replace the saved one or be written to durable storage: either
    // would rotate the credential and stale every verification proof of the provider.
    let request_had_key = config.api_key.is_some();
    enrich_provider_config(&mut config);
    let environment_key = if request_had_key { None } else { config.api_key.clone() };
    if !request_had_key && existing.api_key.is_some() { config.api_key.clone_from(&existing.api_key); }
    let response = prepare_provider_update(&existing, config).map_err(|error| {
        let code = error.to_string();
        (if code == "TEAM_REVISION_CONFLICT" { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST },
            Json(ErrorResponse { error: code }))
    })?;

    let mut durable = response.clone();
    if environment_key.is_some() && durable.api_key == environment_key {
        durable.api_key = None;
    }
    if let Err(reason) = persist_provider_config(&state, &durable, request_had_key).await {
        return Err(provider_persist_error(&response.id, &reason));
    }

    state.registry.update(response.clone()).await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse { error: "Provider settings could not be applied".into() })))?;

    Ok(Json(provider_view(&state, response).await))
}

/// Delete a provider by ID.
async fn delete_provider(
    State(state): State<ProviderApiState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    let _administration = state.registry.administration_guard().await;
    if state.registry.get(&id).await.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("Provider '{id}' not found"),
            }),
        ));
    }

    let was_default = state.registry.default_id().await.as_deref() == Some(id.as_str());

    state.registry.remove(&id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
    })?;

    if let Some(ref sm) = state.settings_manager {
        sm.delete_provider_config(&id).await.map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: format!("Failed to delete persisted provider: {e}"),
                }),
            )
        })?;
        if was_default {
            let _ = sm.set_default_provider_id("").await;
        }
    }
    if let Some(service) = state.provider_service.as_ref() {
        service
            .store()
            .delete(CredentialScope::System, "system", &id)
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        error: format!("Failed to delete protected provider credential: {error}"),
                    }),
                )
            })?;
    }

    Ok(StatusCode::NO_CONTENT)
}

/// List models for a specific provider.
async fn list_models(
    State(state): State<ProviderApiState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<ModelConfig>>, StatusCode> {
    let mut provider = state.registry.get(&id).await.ok_or(StatusCode::NOT_FOUND)?;
    project_team_model_defaults(&mut provider);
    Ok(Json(provider.models))
}

/// Set a provider as the default.
async fn set_default(
    State(state): State<ProviderApiState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    let _administration = state.registry.administration_guard().await;
    let Some(provider) = state.registry.get(&id).await else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("Provider '{id}' not found"),
            }),
        ));
    };

    // The registry yields no default pair for a disabled default provider, so
    // accepting one would leave agents without a model. Refuse before any
    // persistence or registry swap.
    if !provider.enabled {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: format!("Provider '{id}' is disabled"),
            }),
        ));
    }

    if let Some(ref sm) = state.settings_manager {
        sm.set_default_provider_id(&id).await.map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: format!("Failed to persist default provider: {e}"),
                }),
            )
        })?;
    }

    state.registry.set_default(&id).await.map_err(|e| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
    })?;

    // The registry now serves this default, so the saved row is also the
    // value in effect. Recorded only after the swap succeeded.
    if let Some(ref sm) = state.settings_manager {
        sm.record_effective("llm.default_provider", serde_json::json!(id))
            .await;
    }

    Ok(StatusCode::OK)
}

#[derive(Debug, Default, Deserialize)]
struct TestProviderRequest {
    #[serde(default)]
    model: Option<String>,
    /// Optional caller ceiling for the real credential/routing probe.
    #[serde(default)]
    output_token_cap: Option<u32>,
}

#[derive(Serialize)]
struct TestProviderResponse {
    ok: bool,
    provider_id: String,
    model_id: String,
    latency_ms: u128,
    received_text: bool,
}

/// Validate persisted credentials and endpoint routing with a minimal inference
/// request. Secrets are never echoed in the response or logs.
async fn test_provider(
    State(state): State<ProviderApiState>,
    Path(id): Path<String>,
    Json(request): Json<TestProviderRequest>,
) -> Result<Json<TestProviderResponse>, (StatusCode, Json<ErrorResponse>)> {
    let _administration = state.registry.administration_guard().await;
    let provider = state.registry.get(&id).await.ok_or((
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: format!("Provider '{id}' not found"),
        }),
    ))?;
    let model = request
        .model
        .filter(|id| !id.is_empty())
        .or_else(|| provider.default_model.clone())
        .or_else(|| {
            provider
                .models
                .iter()
                .find(|model| model.enabled)
                .map(|model| model.id.clone())
        })
        .ok_or((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "No enabled model is configured for this provider".to_string(),
            }),
        ))?;
    let manager = state.settings_manager.as_ref().ok_or((StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {error:"Model verification persistence is unavailable".into()})))?;
    manager.invalidate_model_verification(&super::model_verification::key(&id,&model)).await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE,Json(ErrorResponse {error:"Previous model verification could not be invalidated".into()})))?;
    let initial_digest = super::model_verification::fingerprint(&provider,state.provider_service.as_deref()).await
        .ok_or((StatusCode::SERVICE_UNAVAILABLE,Json(ErrorResponse {error:"Provider configuration cannot be verified".into()})))?;
    let mut llm_config = state
        .registry
        .resolve_to_llm_config(&id, &model)
        .await
        .ok_or((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "Provider or model is disabled, unavailable, or incomplete".to_string(),
            }),
        ))?;
    if let Some(service) = state.provider_service.as_ref()
        && let Some(record) = service
            .store()
            .get(CredentialScope::System, "system", &id)
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        error: format!("Provider credential lookup failed: {error}"),
                    }),
                )
            })?
    {
        llm_config.api_key = Some(
            service
                .encryption()
                .decrypt(&record.api_key_encrypted)
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ErrorResponse {
                            error: format!("Provider credential could not be decrypted: {error}"),
                        }),
                    )
                })?,
        );
    }
    if llm_config
        .api_key
        .as_deref()
        .is_none_or(|key| key.trim().is_empty())
    {
        if !super::model_verification::permits_anonymous_loopback(llm_config.base_url.as_deref().unwrap_or("")) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "Provider credential is not configured".to_string(),
            }),
        ));
        }
    }

    // The probe is real inference too: use the caller's bounded cap, or the
    // existing response reserve only when the configured model has capacity.
    let configured_model = provider.models.iter().find(|entry| entry.id == model);
    let catalog = crate::llm::catalog::ModelCatalog::global();
    let catalog = catalog.model(&id, &model).or_else(|| {
        // Custom endpoints with bare model IDs historically inherit standard catalog limits.
        if model.contains('/') {
            return None;
        }
        let (provider, bare_model) = crate::llm::registry::split_model_string_pub(&llm_config.model);
        catalog.model(&provider, &bare_model)
    });
    let capacity = configured_model.and_then(|entry| entry.context_window).map(u64::from)
        .or_else(|| catalog.map(|entry| entry.limits.context_window).filter(|limit| *limit > 0));
    let maximum_output = configured_model.and_then(|entry| entry.max_output_tokens).map(u64::from)
        .or_else(|| catalog.map(|entry| entry.limits.max_output).filter(|limit| *limit > 0));
    let mut output_cap = request.output_token_cap.unwrap_or(
        crate::uar::runtime::context::reduce::RESPONSE_RESERVE_TOKENS as u32);
    if let Some(maximum) = maximum_output { output_cap = output_cap.min(u32::try_from(maximum).unwrap_or(u32::MAX)); }
    if output_cap == 0 || capacity.is_none_or(|capacity| capacity <= u64::from(output_cap)) {
        return Err((StatusCode::BAD_REQUEST, Json(ErrorResponse {
            error: "Provider validation requires known model capacity and a positive bounded output allowance".into(),
        })));
    }
    let driver = crate::llm::LiterLlmDriver::from_selected_route(
        crate::config::build_client_config(&llm_config),
        llm_config.model.clone(),
        llm_config.host_provider_kind.as_deref().unwrap_or(&id),
        llm_config.qualified_model_name(),
        model.clone(),
        None,
    )
    .map_err(|error| {
        (
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                error: format!("Provider client initialization failed: {error}"),
            }),
        )
    })?;
    let started = Instant::now();
    let mut validation_request = LlmRequest {
        messages: vec![serde_json::json!({
            "role": "user",
            "content": "Reply with OK."
        })],
        tools: Vec::new(),
        output_token_cap: Some(output_cap),
        tool_choice: None,
        parallel_tool_calls: None,
        cache_strategy: None,
        thinking_config: None,
        anthropic_system: None,
        extra_params: None,
        budget_contract: None,
    };
    crate::uar::runtime::context::normalize::normalize_provider_messages(
        &mut validation_request.messages,
    )
    .map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: format!("Provider validation history failed: {error}"),
            }),
        )
    })?;
    let stream = tokio::time::timeout(Duration::from_secs(30), driver.stream(validation_request))
        .await
        .map_err(|_| {
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(ErrorResponse {
                    error: "Provider validation timed out".to_string(),
                }),
            )
        })?
        .map_err(|error| {
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse {
                    error: format!("Provider validation failed: {error}"),
                }),
            )
        })?;
    let events = tokio::time::timeout(Duration::from_secs(30), stream.collect::<Vec<_>>()).await.map_err(|_| (
        StatusCode::GATEWAY_TIMEOUT, Json(ErrorResponse { error: "Provider validation stream timed out".into() })
    ))?;
    if events.iter().any(Result::is_err) {
        return Err((StatusCode::BAD_GATEWAY, Json(ErrorResponse { error: "Provider validation stream failed".into() })));
    }
    let received_text = events.into_iter().any(|event| {
        matches!(
            event,
            Ok(crate::normalized::NormalizedEvent::MessageDelta { ref text }) if !text.is_empty()
        )
    });
    if !received_text {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                error: "Provider returned no text".to_string(),
            }),
        ));
    }


    let digest = super::model_verification::fingerprint(&provider, state.provider_service.as_deref()).await
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, Json(ErrorResponse {error:"Provider configuration cannot be verified".into()})))?;
    if digest != initial_digest { return Err((StatusCode::CONFLICT,Json(ErrorResponse {error:"Provider changed during verification; retry with the current configuration".into()}))); }
    let proof = super::model_verification::ModelVerification { verified_at:chrono::Utc::now(), configuration_digest:digest };
    manager.record_model_verification(&super::model_verification::key(&id, &model), serde_json::json!(proof)).await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, Json(ErrorResponse {error:"Model verification receipt could not be persisted".into()})))?;
    Ok(Json(TestProviderResponse {
        ok: true,
        provider_id: id,
        model_id: model,
        latency_ms: started.elapsed().as_millis(),
        received_text,
    }))
}

// =============================================================================
// RESPONSE TYPES
// =============================================================================

#[derive(Serialize)]
struct ProvidersResponse {
    providers: Vec<ProviderView>,
    default_id: Option<String>,
}

#[derive(Serialize)]
struct ProviderView {
    id: String,
    display_name: String,
    base_url: String,
    protocol: crate::llm::registry::ProtocolSetting,
    default_model: Option<String>,
    models: Vec<ModelConfig>,
    enabled: bool,
    credential_configured: bool,
    model_verifications: std::collections::BTreeMap<String, super::model_verification::ModelVerification>,
}

fn project_team_model_defaults(provider: &mut ProviderConfig) {
    if provider.base_url.trim().is_empty()
        || matches!(provider.protocol, crate::llm::registry::ProtocolSetting::Responses) { return; }
    for model in &mut provider.models {
        model.execution_profile.get_or_insert_with(Default::default);
    }
}

async fn provider_view(state: &ProviderApiState, mut provider: ProviderConfig) -> ProviderView {
    let protected = if let Some(service) = state.provider_service.as_ref() {
        service
            .store()
            .get(CredentialScope::System, "system", &provider.id)
            .await
            .ok()
            .flatten()
            .is_some()
    } else {
        false
    };
    let mut model_verifications = std::collections::BTreeMap::new();
    for model in &provider.models {
        if let Some(proof) = super::model_verification::current(&provider, &model.id, state.settings_manager.as_deref(), state.provider_service.as_deref()).await {
            model_verifications.insert(model.id.clone(), proof);
        }
    }
    project_team_model_defaults(&mut provider);
    ProviderView {
        model_verifications,
        id: provider.id,
        display_name: provider.display_name,
        base_url: provider.base_url,
        protocol: provider.protocol,
        default_model: provider.default_model,
        models: provider.models,
        enabled: provider.enabled,
        credential_configured: protected
            || provider
                .api_key
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty()),
    }
}

#[derive(Serialize, Deserialize)]
struct ErrorResponse {
    error: String,
}

/// One provider's health entry in `GET /health` (CH-03).
#[derive(Serialize)]
struct ProviderHealthEntry {
    healthy: bool,
    consecutive_errors: u32,
    cooldown_remaining_secs: Option<u64>,
}

#[derive(Serialize)]
struct ProviderHealthResponse {
    providers: std::collections::HashMap<String, ProviderHealthEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AppConfig,
        uar::persistence::{PersistenceLayer, providers::surreal::SurrealDbProvider},
    };
    use serde_json::json;

    async fn test_persistence() -> (Arc<dyn PersistenceLayer>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("provider API test tempdir must be creatable");
        let url = format!("surrealkv://{}", dir.path().to_string_lossy());
        let provider = SurrealDbProvider::new(&url, None, None, None, None)
            .await
            .expect("provider API test database must start");
        (Arc::new(provider), dir)
    }

    fn test_config() -> AppConfig {
        serde_json::from_value(json!({
            "server": {
                "port": 3000,
                "host": "127.0.0.1"
            },
            "security": {
                "jwt_required": false,
                "jwt_secret": "test-secret"
            },
            "resilience": {
                "rate_limit_enabled": false,
                "requests_per_second": 5.0,
                "burst_size": 10.0
            },
            "persistence": {
                "provider": "surreal",
                "database_url": "memory://provider-api-test",
                "vector_dimension": 384,
                "external_cache_enabled": false
            }
        }))
        .expect("minimal provider API test config must deserialize")
    }

    fn provider(id: &str) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            display_name: id.to_string(),
            base_url: format!("https://{id}.example.test/v1"),
            api_key: None,
            protocol: crate::llm::registry::ProtocolSetting::Auto,
            default_model: None,
            models: Vec::new(),
            enabled: true,
        }
    }

    async fn registry_with_two_providers() -> Arc<ProviderRegistry> {
        let registry = Arc::new(ProviderRegistry::new());
        registry
            .register(provider("provider-a"))
            .await
            .expect("provider-a must register");
        registry
            .register(provider("provider-b"))
            .await
            .expect("provider-b must register");
        registry
            .set_default("provider-a")
            .await
            .expect("provider-a must become the initial default");
        registry
    }

    #[tokio::test]
    async fn set_default_persistence_failure_preserves_live_default() {
        let (persistence, _dir) = test_persistence().await;
        let settings_manager = Arc::new(SettingsManager::new(persistence));
        let registry = registry_with_two_providers().await;
        let durable_before = settings_manager.get_default_provider_id().await;

        let error = set_default(
            State(ProviderApiState {
                registry: Arc::clone(&registry),
                settings_manager: Some(Arc::clone(&settings_manager)),
                provider_service: None,
                admin_auth_required: false,
                admin_key: None,
            }),
            Path("provider-b".to_string()),
        )
        .await
        .expect_err("an uninitialized settings manager must reject the durable write");

        assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            error
                .1
                .0
                .error
                .contains("Failed to persist default provider")
        );
        assert_eq!(registry.default_id().await.as_deref(), Some("provider-a"));
        assert_eq!(
            settings_manager.get_default_provider_id().await,
            durable_before
        );
    }

    #[tokio::test]
    async fn set_default_missing_provider_preserves_defaults() {
        let (persistence, _dir) = test_persistence().await;
        let settings_manager = Arc::new(SettingsManager::new(persistence));
        let registry = registry_with_two_providers().await;
        let durable_before = settings_manager.get_default_provider_id().await;

        let error = set_default(
            State(ProviderApiState {
                registry: Arc::clone(&registry),
                settings_manager: Some(Arc::clone(&settings_manager)),
                provider_service: None,
                admin_auth_required: false,
                admin_key: None,
            }),
            Path("missing-provider".to_string()),
        )
        .await
        .expect_err("an unregistered provider must be rejected");

        assert_eq!(error.0, StatusCode::NOT_FOUND);
        assert_eq!(registry.default_id().await.as_deref(), Some("provider-a"));
        assert_eq!(
            settings_manager.get_default_provider_id().await,
            durable_before
        );
    }

    #[tokio::test]
    async fn set_default_disabled_provider_is_refused_before_any_write() {
        let (persistence, _dir) = test_persistence().await;
        let settings_manager = Arc::new(SettingsManager::new(persistence));
        let registry = registry_with_two_providers().await;
        registry
            .register(ProviderConfig {
                enabled: false,
                ..provider("provider-off")
            })
            .await
            .expect("disabled provider must register");
        let durable_before = settings_manager.get_default_provider_id().await;

        let error = set_default(
            State(ProviderApiState {
                registry: Arc::clone(&registry),
                settings_manager: Some(Arc::clone(&settings_manager)),
                provider_service: None,
                admin_auth_required: false,
                admin_key: None,
            }),
            Path("provider-off".to_string()),
        )
        .await
        .expect_err("a disabled provider must not become the default");

        assert_eq!(error.0, StatusCode::CONFLICT);
        assert_eq!(error.1.0.error, "Provider 'provider-off' is disabled");
        assert_eq!(registry.default_id().await.as_deref(), Some("provider-a"));
        assert_eq!(
            settings_manager.get_default_provider_id().await,
            durable_before
        );
    }

    #[tokio::test]
    async fn set_default_success_survives_fresh_manager() {
        let (persistence, _dir) = test_persistence().await;
        let settings_manager = Arc::new(SettingsManager::new(Arc::clone(&persistence)));
        settings_manager
            .initialize(&test_config())
            .await
            .expect("settings must initialize");
        settings_manager
            .set_default_provider_id("provider-a")
            .await
            .expect("initial durable default must persist");
        let registry = registry_with_two_providers().await;

        let status = match set_default(
            State(ProviderApiState {
                registry: Arc::clone(&registry),
                settings_manager: Some(Arc::clone(&settings_manager)),
                provider_service: None,
                admin_auth_required: false,
                admin_key: None,
            }),
            Path("provider-b".to_string()),
        )
        .await
        {
            Ok(status) => status,
            Err((status, Json(error))) => {
                panic!("default selection failed with {status}: {}", error.error)
            }
        };

        assert_eq!(status, StatusCode::OK);
        assert_eq!(registry.default_id().await.as_deref(), Some("provider-b"));

        let fresh_manager = SettingsManager::new(persistence);
        fresh_manager
            .initialize(&test_config())
            .await
            .expect("fresh settings manager must reconstruct persisted state");
        assert_eq!(
            fresh_manager.get_default_provider_id().await.as_deref(),
            Some("provider-b")
        );
    }
}
