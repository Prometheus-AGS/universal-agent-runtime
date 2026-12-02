//! LLM driver traits and implementations.
//!
//! This module provides protocol-agnostic abstractions for interacting with
//! Large Language Models via the liter-llm universal client library.
//!
//! # Overview
//!
//! The [`LlmDriver`] trait defines the core streaming interface that all
//! LLM implementations must support. The [`Orchestrator`] builds on top
//! of drivers to provide tool loop execution.
//!
//! # Driver
//!
//! - [`LiterLlmDriver`]: Universal driver using liter-llm for 142+ providers

pub mod anthropic_cache;
pub mod anthropic_driver;
mod anthropic_sse;
pub mod anthropic_streaming;
pub mod anthropic_types;
pub mod benchmarks;
pub mod capability_registry;
pub mod catalog;
pub mod external_driver;
pub mod health;
pub(crate) mod inline_image;
pub(crate) mod inline_reasoning;
pub mod liter_driver;
pub mod mock_driver;
pub mod orchestrator;
pub mod prompt_dialect;
pub mod provider_error;
pub mod registry;
pub mod response_format;
pub mod router;
pub(crate) mod task_classifier;
pub(crate) mod team_failure;
pub mod team_profile;
mod tool_call_identity;
pub mod tool_extractor;
pub mod tool_normalizer;
pub mod xml_tool_injector;

pub use catalog::ModelCatalog;
pub use external_driver::{ExternalDriverHandler, ExternalDriverStream, ExternalLlmDriver};
pub use health::{ProviderHealthMonitor, ProviderHealthSnapshot};
pub use liter_driver::LiterLlmDriver;
pub use orchestrator::{
    DestinationRequestPreparation, DestinationRequestPreparations, Orchestrator,
    ProtectedContinuity, ToolApprovalGate, ToolApprovalResult,
};
pub use provider_error::{ProviderError, ProviderErrorKind};
pub use registry::{ProviderConfig, ProviderRegistry};
pub use router::ModelRouter;

use crate::normalized::NormalizedEvent;
use futures::Stream;

pub mod local_only;

/// Extract the provider name from a "provider/model" string.
#[must_use]
pub fn detect_provider(model: &str) -> &str {
    model.split('/').next().unwrap_or("unknown")
}

/// Check if the native Anthropic driver is enabled (default: true).
#[must_use]
pub fn anthropic_native_driver_enabled() -> bool {
    std::env::var("ANTHROPIC_NATIVE_DRIVER")
        .map(|v| v != "false" && v != "0")
        .unwrap_or(true)
}

/// A message in a conversation.
///
/// Messages can contain either simple text content or multimodal content
/// with images and text parts.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Message {
    /// Role of the message author.
    pub role: MessageRole,
    /// Content of the message (text or multimodal parts).
    #[serde(flatten)]
    pub content: MessageContent,
    /// Optional tool call ID (for tool responses).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Optional tool calls made by the assistant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

/// Message content - either simple text or multimodal parts.
///
/// This enum allows backward compatibility with text-only messages
/// while supporting the new multimodal content format.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    /// Simple text content (backward compatible).
    Text { content: String },
    /// Multimodal content with text and image parts.
    Parts { content: Vec<ContentPart> },
}

impl MessageContent {
    /// Create simple text content.
    #[must_use]
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text { content: s.into() }
    }

    /// Create multimodal content from parts.
    #[must_use]
    pub fn parts(parts: Vec<ContentPart>) -> Self {
        Self::Parts { content: parts }
    }

    /// Get the text content (first text part or entire string).
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { content } => Some(content),
            Self::Parts { content } => content.iter().find_map(|p| {
                if let ContentPart::Text { text } = p {
                    Some(text.as_str())
                } else {
                    None
                }
            }),
        }
    }

    /// Get a mutable reference to the text content.
    #[must_use]
    pub fn as_text_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Text { content } => Some(content),
            Self::Parts { .. } => None,
        }
    }

    /// Check if this content contains any images.
    #[must_use]
    pub fn has_images(&self) -> bool {
        matches!(self, Self::Parts { content } if content.iter().any(|p| matches!(p, ContentPart::ImageUrl { .. })))
    }

    /// Check if the content is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Text { content } => content.is_empty(),
            Self::Parts { content } => content.is_empty(),
        }
    }
}

impl Default for MessageContent {
    fn default() -> Self {
        Self::text("")
    }
}

impl From<String> for MessageContent {
    fn from(s: String) -> Self {
        Self::text(s)
    }
}

impl From<&str> for MessageContent {
    fn from(s: &str) -> Self {
        Self::text(s)
    }
}

impl std::fmt::Display for MessageContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.as_text() {
            Some(text) => write!(f, "{text}"),
            None => write!(f, "[multimodal content]"),
        }
    }
}

/// A content part for multimodal messages.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Text content.
    Text {
        /// The text content.
        text: String,
    },
    /// Image content (URL or base64 data URL).
    ImageUrl {
        /// Image URL configuration.
        image_url: ImageUrl,
    },
}

impl ContentPart {
    /// Create a text content part.
    #[must_use]
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text { text: s.into() }
    }

    /// Create an image URL content part.
    #[must_use]
    pub fn image_url(url: impl Into<String>) -> Self {
        Self::ImageUrl {
            image_url: ImageUrl {
                url: url.into(),
                detail: None,
            },
        }
    }

    /// Create an image URL content part with detail level.
    #[must_use]
    pub fn image_url_with_detail(url: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::ImageUrl {
            image_url: ImageUrl {
                url: url.into(),
                detail: Some(detail.into()),
            },
        }
    }
}

/// Image URL configuration for multimodal content.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ImageUrl {
    /// Image URL (can be HTTP URL or base64 data URL).
    pub url: String,
    /// Detail level for image processing: "auto", "low", or "high".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl std::fmt::Debug for ImageUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use sha2::{Digest as _, Sha256};

        let url_kind = if self.url.starts_with("data:image/png;base64,") {
            "inline_png_data_url"
        } else if self.url.starts_with("data:image/jpeg;base64,") {
            "inline_jpeg_data_url"
        } else if self.url.starts_with("data:") {
            "other_data_url"
        } else {
            "non_inline_url"
        };
        let detail = match self.detail.as_deref() {
            Some("auto") => "auto",
            Some("low") => "low",
            Some("high") => "high",
            Some(_) => "unsupported",
            None => "none",
        };
        let digest = Sha256::digest(self.url.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        formatter.debug_struct("ImageUrl")
            .field("url_kind", &url_kind)
            .field("url_bytes", &self.url.len())
            .field("url_sha256", &digest)
            .field("detail", &detail)
            .finish()
    }
}

/// Role of a message author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    /// System prompt.
    System,
    /// User message.
    User,
    /// Assistant response.
    Assistant,
    /// Tool response.
    Tool,
}

/// A tool call made by the assistant.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCall {
    /// Unique identifier for this tool call.
    pub id: String,
    /// Type of tool (always "function" for now).
    #[serde(rename = "type")]
    pub call_type: String,
    /// Function details.
    pub function: ToolCallFunction,
}

/// Function details in a tool call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCallFunction {
    /// Function name.
    pub name: String,
    /// Arguments as JSON string.
    pub arguments: String,
}

/// Provider transform applied after Liter serializes the common chat request.
///
/// Profiles are resolved by the trusted host for one exact endpoint and model.
/// This enum records wire behavior; it does not infer compatibility from a
/// provider or model name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointRequestTransform {
    /// Liter's OpenAI-compatible chat body with `extra_body` merged at the
    /// top level and the streaming flag controlled by the transport.
    OpenAiCompatibleChatV1,
    /// Liter's Anthropic Messages transform, including the documented
    /// extended-thinking output adjustment.
    AnthropicMessagesV1,
}

/// Exact, versioned endpoint settings contract selected by the trusted host.
///
/// `allowed_request_fields` names final top-level wire fields. An absent
/// `output_ceiling` means the profile is intentionally unable to support a
/// guaranteed-fit dispatch until evidence establishes an enforceable limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRequestProfile {
    pub profile_id: String,
    pub profile_revision: String,
    pub provider_id: String,
    pub endpoint_kind: String,
    /// Fingerprint of the exact normalized endpoint bound to the driver.
    pub endpoint_fingerprint: String,
    pub qualified_model: String,
    /// Exact model value emitted after the pinned provider transform.
    pub wire_model: String,
    pub model_revision: String,
    pub settings_revision: String,
    pub transform: EndpointRequestTransform,
    pub allowed_request_fields: Vec<String>,
    pub output_ceiling: Option<crate::uar::runtime::context::budget::OutputCeilingField>,
}

/// Redacted proof of the exact profiled serialization validated before dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfiledWireReceipt {
    pub sha256: String,
    pub serialized_bytes: usize,
    pub counted_tokens: Option<u64>,
}

/// Provider-independent tool selection requested by a caller.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "name", rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model decides whether to call a tool.
    Auto,
    /// The model must not call a tool.
    None,
    /// The model must call at least one tool.
    Required,
    /// The model must call this declared tool.
    Named(String),
}

/// Request to an LLM driver.
#[derive(Debug, Clone)]
pub struct LlmRequest {
    /// Conversation messages.
    pub messages: Vec<serde_json::Value>,
    /// Available tools in `OpenAI` function schema format.
    pub tools: Vec<serde_json::Value>,
    /// Explicit caller selection; absent preserves the driver default.
    pub tool_choice: Option<ToolChoice>,
    /// Explicit caller parallelism preference, overriding configured defaults.
    pub parallel_tool_calls: Option<bool>,
    /// Restriction-only output ceiling requested by the HTTP caller.
    pub output_token_cap: Option<u32>,
    /// Anthropic-specific: cache strategy to apply before sending.
    /// Ignored by non-Anthropic drivers.
    pub cache_strategy: Option<anthropic_cache::CacheStrategy>,
    /// Anthropic-specific: extended thinking configuration.
    /// Ignored by non-Anthropic drivers.
    pub thinking_config: Option<anthropic_types::ThinkingConfig>,
    /// Anthropic-specific: system blocks (supports cache_control per block).
    /// When present, the driver uses these instead of extracting from messages.
    /// Ignored by non-Anthropic drivers.
    pub anthropic_system: Option<Vec<serde_json::Value>>,
    /// Provider-dialect-specific extra request-body parameters (CH-04), e.g.
    /// from [`prompt_dialect::PromptDialectEngine::request_params`]. Merged
    /// into liter-llm's `ChatCompletionRequest::extra_body` by
    /// [`LiterLlmDriver`]; ignored by drivers that don't support it.
    pub extra_params: Option<serde_json::Value>,
    /// Optional proven destination budget contract. Leaf drivers enforce this
    /// against their final wire representation immediately before dispatch.
    pub budget_contract: Option<crate::uar::runtime::context::budget::RequestBudgetContract>,
}

impl LlmRequest {
    /// Validate explicit tool selection against the declared tool set.
    pub fn validate_tool_controls(&self) -> anyhow::Result<()> {
        match self.tool_choice.as_ref() {
            Some(ToolChoice::Required) if self.tools.is_empty() => {
                anyhow::bail!("tool_choice required needs at least one declared tool");
            }
            Some(ToolChoice::Named(name))
                if !self.tools.iter().any(|tool| {
                    tool.pointer("/function/name")
                        .and_then(serde_json::Value::as_str)
                        == Some(name.as_str())
                }) =>
            {
                anyhow::bail!("tool_choice names an undeclared tool: {name}")
            }
            _ => Ok(()),
        }
    }
}

/// Proven reservation evidence from a driver's already prepared final request.
///
/// This is available only from a captured driver that can serialize the same
/// endpoint-bound representation it will dispatch. Image evidence is specific
/// to the admitted synthetic endpoint and never inferred from a model name.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedFinalWireBudget {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) bounded_image_wire_sha256: Option<[u8; 32]>,
}

/// Trait for LLM streaming drivers.
///
/// Implementations of this trait provide streaming access to LLM responses,
/// emitting [`NormalizedEvent`]s as the model generates output.
#[async_trait::async_trait]
pub trait LlmDriver: Send + Sync {
    /// Select another model on this exact provider/client binding. The trusted
    /// host checks the child's policy before calling; this grants no authority.
    /// Implementations must not resolve new credentials or change endpoints.
    ///
    /// # Errors
    /// Host drivers without model-rebinding support refuse it. The host can
    /// still share the original driver for its original model unchanged.
    fn with_bound_model(&self, _model: &str) -> anyhow::Result<std::sync::Arc<dyn LlmDriver>> {
        anyhow::bail!("This model driver cannot rebind an inherited client");
    }

    /// Whether this captured driver binding uses the ordinary generic chat
    /// adapter that preserves admitted inline-image parts on its wire format.
    ///
    /// This is a construction fact, not a provider or model-name capability
    /// declaration. Native adapters retain their own established paths.
    fn supports_admitted_inline_images(&self) -> bool {
        false
    }

    /// Whether the governed graph host supplies native media separately from
    /// the registered router's textual dialogue projection.
    #[doc(hidden)]
    fn supplies_typed_graph_media(&self) -> bool {
        false
    }

    /// Return a final-wire input bound for a request carrying a proven budget
    /// contract. Drivers without captured final-wire preparation must refuse;
    /// a generic request serializer is not equivalent evidence.
    fn prepared_final_wire_budget(
        &self,
        request: &LlmRequest,
    ) -> anyhow::Result<PreparedFinalWireBudget> {
        anyhow::ensure!(
            request.budget_contract.is_some(),
            "prepared final-wire budget requires a request budget contract"
        );
        anyhow::bail!("LLM driver has no supported final-wire budget contract")
    }

    /// Stream a response from the LLM.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the connection is interrupted.
    async fn stream(
        &self,
        req: LlmRequest,
    ) -> anyhow::Result<std::pin::Pin<Box<dyn Stream<Item = anyhow::Result<NormalizedEvent>> + Send>>>;
}
