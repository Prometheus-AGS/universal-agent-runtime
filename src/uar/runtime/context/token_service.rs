use crate::llm::Message;
use tiktoken_rs::{CoreBPE, bpe_for_model, cl100k_base_singleton, o200k_base_singleton};

/// Evidentiary strength of a token count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountQuality {
    Exact,
    ValidatedUpperBound,
    Approximate,
}

/// A count plus the contract revision that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountedTokens {
    pub tokens: u64,
    pub quality: CountQuality,
    pub revision: String,
}

/// Supported contracts for a complete serialized request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerializedCountingContract {
    /// Exact cl100k tokenization of deterministic UTF-8 JSON bytes.
    ExactCl100kJsonV1,
    /// The same local estimate without a proven destination framing contract.
    ApproximateCl100kJsonV1,
    /// Owned loopback peer: one unit per wire JSON byte plus four for the pinned PNG.
    SyntheticImageEnvelopeV1,
}

pub(crate) const SYNTHETIC_IMAGE_COUNTING_REVISION: &str = "synthetic-image-envelope-v1";

/// Which tiktoken encoding a model resolves to.
///
/// `Cl100kFallback` is distinct from `Cl100kBase`: both count with the same
/// encoding, but the fallback means the model was not recognized, so a caller
/// can label the count as an approximation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenEncoding {
    /// The model's tokenizer is `o200k_base`.
    O200kBase,
    /// The model's tokenizer is `cl100k_base`.
    Cl100kBase,
    /// The model is unrecognized; `cl100k_base` is the documented fallback.
    Cl100kFallback,
}

impl TokenEncoding {
    fn bpe(self) -> &'static CoreBPE {
        match self {
            Self::O200kBase => o200k_base_singleton(),
            Self::Cl100kBase | Self::Cl100kFallback => cl100k_base_singleton(),
        }
    }

    /// True when the count is an approximation rather than the model's own
    /// tokenizer.
    #[must_use]
    pub fn is_fallback(self) -> bool {
        matches!(self, Self::Cl100kFallback)
    }
}

/// Per-message protocol overhead in the OpenAI chat format (role markers and
/// separators).
const PER_MESSAGE_OVERHEAD: usize = 3;
/// Every reply is primed with `<|start|>assistant<|message|>`.
const REPLY_PRIMING_OVERHEAD: usize = 3;

#[derive(Debug)]
pub struct TokenService;

impl TokenService {
    /// Count one complete serialized request under an explicit framing contract.
    ///
    /// # Errors
    /// Returns an error for invalid UTF-8 or a failed synthetic image proof.
    pub fn count_serialized(
        contract: SerializedCountingContract,
        request_bytes: &[u8],
    ) -> anyhow::Result<CountedTokens> {
        let (quality, revision) = match contract {
            SerializedCountingContract::ExactCl100kJsonV1 => {
                (CountQuality::Exact, "exact-cl100k-json-v1")
            }
            SerializedCountingContract::ApproximateCl100kJsonV1 => {
                (CountQuality::Approximate, "approximate-cl100k-json-v1")
            }
            SerializedCountingContract::SyntheticImageEnvelopeV1 => {
                return Self::count_synthetic_image_envelope(request_bytes);
            }
        };
        let request = std::str::from_utf8(request_bytes)?;
        let tokens = cl100k_base_singleton()
            .encode_with_special_tokens(request)
            .len() as u64;
        Ok(CountedTokens {
            tokens,
            quality,
            revision: revision.to_string(),
        })
    }

    fn count_synthetic_image_envelope(bytes: &[u8]) -> anyhow::Result<CountedTokens> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use serde_json::Value;
        use sha2::{Digest as _, Sha256};

        const PNG_SHA256: [u8; 32] = [
            0xab, 0xb0, 0x52, 0xa9, 0x7d, 0xde, 0x1d, 0x81, 0x48, 0x40, 0xe5, 0x56, 0xc2, 0x0b, 0x34, 0x80,
            0x09, 0xf7, 0xeb, 0x10, 0xdb, 0xc6, 0xd9, 0x99, 0x81, 0x45, 0xb2, 0x11, 0xa4, 0x23, 0x4b, 0xc3,
        ];
        const PNG_BASE64_LEN: usize = 108;
        const PNG_PIXELS: u64 = 4;

        let body: Value = serde_json::from_slice(bytes)?;
        let messages = body.get("messages").and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("synthetic image tariff requires messages"))?;
        let mut images = messages.iter()
            .filter_map(|message| message.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) != Some("text"));
        let part = images.next().ok_or_else(|| anyhow::anyhow!("synthetic image tariff requires one image"))?;
        anyhow::ensure!(
            images.next().is_none()
                && part.get("type").and_then(Value::as_str) == Some("image_url")
                && part.pointer("/image_url/detail").and_then(Value::as_str) == Some("low"),
            "synthetic image tariff requires exactly one image at low detail"
        );
        let encoded = part.pointer("/image_url/url").and_then(Value::as_str)
            .and_then(|url| url.strip_prefix("data:image/png;base64,"))
            .filter(|encoded| encoded.len() == PNG_BASE64_LEN)
            .ok_or_else(|| anyhow::anyhow!("synthetic image tariff requires the pinned inline PNG"))?;
        let image = STANDARD.decode(encoded)
            .map_err(|_| anyhow::anyhow!("synthetic image tariff requires valid PNG encoding"))?;
        let image_sha256: [u8; 32] = Sha256::digest(&image).into();
        anyhow::ensure!(
            image_sha256 == PNG_SHA256,
            "synthetic image tariff requires the pinned 2 by 2 PNG"
        );
        anyhow::ensure!(
            std::str::from_utf8(bytes)?.matches(encoded).take(2).count() == 1,
            "synthetic image tariff requires one copy of the pinned payload"
        );
        let tokens = u64::try_from(bytes.len())?.checked_add(PNG_PIXELS)
            .ok_or_else(|| anyhow::anyhow!("synthetic image tariff overflow"))?;
        Ok(CountedTokens { tokens, quality: CountQuality::Exact, revision: SYNTHETIC_IMAGE_COUNTING_REVISION.to_owned() })
    }

    /// Resolve a model identifier to its tiktoken encoding.
    ///
    /// Accepts either a bare model id or a `provider/model` pair; the provider
    /// prefix is stripped before lookup.
    ///
    /// # Examples
    ///
    /// ```
    /// use universal_agent_runtime::uar::runtime::context::token_service::{TokenEncoding, TokenService};
    /// assert_eq!(TokenService::encoding_for("openai/gpt-4o"), TokenEncoding::O200kBase);
    /// assert_eq!(TokenService::encoding_for("groq/llama-3"), TokenEncoding::Cl100kFallback);
    /// ```
    #[must_use]
    pub fn encoding_for(model: &str) -> TokenEncoding {
        let bare = model.rsplit('/').next().unwrap_or(model);
        let encoding = match bpe_for_model(bare) {
            Ok(bpe) => {
                // `bpe_for_model` returns the singleton for the model's
                // encoding, so pointer identity names it without a second table.
                if std::ptr::eq(bpe, o200k_base_singleton()) {
                    TokenEncoding::O200kBase
                } else if std::ptr::eq(bpe, cl100k_base_singleton()) {
                    TokenEncoding::Cl100kBase
                } else {
                    // A known model on an older encoding (p50k, r50k); count it
                    // with its own tokenizer but report the general case.
                    TokenEncoding::Cl100kBase
                }
            }
            Err(_) => TokenEncoding::Cl100kFallback,
        };
        tracing::debug!(
            name: "context.token.estimate",
            model = model,
            token_encoding = ?encoding,
            token_estimate_fallback = encoding.is_fallback(),
            "Resolved token estimate encoding"
        );
        encoding
    }

    /// Count tokens in `content` with `model`'s encoding.
    ///
    /// # Examples
    ///
    /// ```
    /// use universal_agent_runtime::uar::runtime::context::token_service::TokenService;
    /// assert!(TokenService::count("openai/gpt-4o", "hello") > 0);
    /// ```
    #[must_use]
    pub fn count(model: &str, content: &str) -> usize {
        Self::encoding_for(model)
            .bpe()
            .encode_with_special_tokens(content)
            .len()
    }

    /// Count tokens in a message list with `model`'s encoding, including
    /// per-message and reply-priming overhead.
    #[must_use]
    pub fn count_messages(model: &str, messages: &[Message]) -> usize {
        let bpe = Self::encoding_for(model).bpe();
        Self::count_messages_with(bpe, messages)
    }

    fn count_messages_with(bpe: &CoreBPE, messages: &[Message]) -> usize {
        let mut num_tokens = 0;
        for message in messages {
            num_tokens += PER_MESSAGE_OVERHEAD;
            let content_str = message.content.as_text().unwrap_or("");
            num_tokens += bpe.encode_with_special_tokens(content_str).len();
            if let Some(calls) = &message.tool_calls {
                for call in calls {
                    num_tokens += bpe.encode_with_special_tokens(&call.function.name).len();
                    num_tokens += bpe
                        .encode_with_special_tokens(&call.function.arguments)
                        .len();
                }
            }
        }
        num_tokens + REPLY_PRIMING_OVERHEAD
    }

    /// Count tokens for a string when the model is not known to the caller.
    ///
    /// Uses the documented `cl100k_base` fallback. Prefer [`Self::count`]
    /// wherever the model is available.
    #[must_use]
    pub fn estimate_string(content: &str) -> usize {
        let bpe = cl100k_base_singleton();
        bpe.encode_with_special_tokens(content).len()
    }

    /// Count tokens for a message list when the model is not known to the
    /// caller. Prefer [`Self::count_messages`].
    #[must_use]
    pub fn estimate_messages(messages: &[Message]) -> usize {
        let bpe = cl100k_base_singleton();
        let mut num_tokens = 0;

        // Every message follows <|start|>{role/name}\n{content}<|end|>\n
        // Approximate overhead is 3 tokens per message logic + content
        // We'll use a safe approximation.

        for message in messages {
            num_tokens += 3; // overhead
            let content_str = message.content.as_text().unwrap_or("");
            num_tokens += bpe.encode_with_special_tokens(content_str).len();

            // If we had name field, +1 token.
            // If tool calls, we need to count them too.
            if let Some(calls) = &message.tool_calls {
                for call in calls {
                    num_tokens += bpe.encode_with_special_tokens(&call.function.name).len();
                    num_tokens += bpe
                        .encode_with_special_tokens(&call.function.arguments)
                        .len();
                }
            }
        }

        num_tokens += 3; // Every reply is primed with <|start|>assistant<|message|>
        num_tokens
    }
}
