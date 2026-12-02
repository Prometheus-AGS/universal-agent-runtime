//! Bounded reattachment from the host's latest activation state.

use crate::config::SkillReattachmentBudget;
use serde::Serialize;
use sha2::{Digest, Sha256};
use crate::llm::{Message, MessageContent, MessageRole};
use crate::uar::runtime::context::token_service::TokenService;
use crate::uar::runtime::prompt::{PromptFragment, RenderOptions, render_with_options};

use super::activation::ActivatedSkill;

/// Content-free evidence about the actual initial request attachment. These
/// tokenizer estimates do not certify an exact destination framing contract.
#[derive(Debug, Clone, Serialize)]
pub struct SkillReattachmentReceipt {
    pub schema_version: u32,
    pub scope: &'static str,
    pub model: String,
    pub count_quality: &'static str,
    pub counting_revision: &'static str,
    pub per_skill_tokens: usize,
    pub total_tokens: usize,
    pub context_limit: usize,
    pub reserve_tokens: usize,
    pub request_input_limit: usize,
    pub history_tokens: usize,
    pub request_tokens: usize,
    pub rendered_tokens: usize,
    pub rendered_sha256: String,
    pub fragments: Vec<SkillFragmentReceipt>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillFragmentReceipt {
    pub fragment_id: String,
    pub skill_id: Option<String>,
    pub original_body_tokens: usize,
    pub retained_body_tokens: usize,
    pub original_body_sha256: String,
    pub retained_body_sha256: String,
    pub original_rendered_tokens: usize,
    pub retained_rendered_tokens: usize,
    pub original_rendered_sha256: String,
    pub retained_rendered_sha256: String,
    pub retained: bool,
    pub truncated: bool,
}

fn digest(content: &str) -> String {
    let mut result = String::from("sha256:");
    for byte in Sha256::digest(content.as_bytes()) {
        use std::fmt::Write as _;
        let _ = write!(result, "{byte:02x}");
    }
    result
}

/// An active body is required in full. No truncated or partial request escapes.
#[derive(Debug, thiserror::Error)]
#[error("skill_budget_overflow: {scope} requires {required} tokens, limit {limit}")]
pub struct SkillBudgetOverflow {
    pub scope: &'static str,
    pub required: usize,
    pub limit: usize,
}

fn check_limit(scope: &'static str, required: usize, limit: usize) -> Result<(), SkillBudgetOverflow> {
    if required > limit {
        return Err(SkillBudgetOverflow { scope, required, limit });
    }
    Ok(())
}

/// Place the projection after reduced history and before a pending final user
/// request. Completed assistant/tool groups remain contiguous.
pub(crate) fn insertion_index(len: usize, ends_with_user: bool) -> usize {
    len.saturating_sub(usize::from(ends_with_user))
}

fn body_fragments(active: &[ActivatedSkill]) -> Vec<PromptFragment> {
    active.iter().map(ActivatedSkill::fragment).collect()
}

/// Attach exact active instructions to a request copy, leaving canonical history body-free.
pub fn reattach_skills(
    history: &[Message], active: &[ActivatedSkill], model: &str, context_limit: usize,
    budget: SkillReattachmentBudget, options: RenderOptions,
) -> Result<(Vec<Message>, Vec<PromptFragment>), SkillBudgetOverflow> {
    reattach_fragments(history, &body_fragments(active), model, context_limit, budget, options)
}

/// Initial attachment with evidence from the same exact projection.
pub fn reattach_skills_with_receipt(
    history: &[Message], active: &[ActivatedSkill], model: &str, context_limit: usize,
    budget: SkillReattachmentBudget, options: RenderOptions,
) -> Result<(Vec<Message>, Vec<PromptFragment>, SkillReattachmentReceipt), SkillBudgetOverflow> {
    reattach_fragments_with_receipt(history, &body_fragments(active), model, context_limit, budget, options)
}

/// Check the instruction section using the selected destination's rendering.
pub(crate) fn render_bounded_bodies(
    bodies: &[PromptFragment], model: &str, budget: SkillReattachmentBudget, options: RenderOptions,
) -> Result<String, SkillBudgetOverflow> {
    for body in bodies {
        let rendered = render_with_options(std::slice::from_ref(body), options);
        check_limit("per_skill", TokenService::count(model, &rendered), budget.per_skill_tokens)?;
    }
    let rendered = render_with_options(bodies, options);
    check_limit("active_skills", TokenService::count(model, &rendered), budget.total_tokens)?;
    Ok(rendered)
}

fn fragment_receipts(fragments: &[PromptFragment], model: &str, options: RenderOptions) -> Vec<SkillFragmentReceipt> {
    fragments.iter().map(|body| {
        let rendered = render_with_options(std::slice::from_ref(body), options);
        let body_tokens = TokenService::count(model, &body.content);
        let rendered_tokens = TokenService::count(model, &rendered);
        let body_hash = digest(&body.content);
        let rendered_hash = digest(&rendered);
        SkillFragmentReceipt {
            fragment_id: body.id.clone(), skill_id: body.id.strip_prefix("skill.").map(str::to_owned),
            original_body_tokens: body_tokens, retained_body_tokens: body_tokens,
            original_body_sha256: body_hash.clone(), retained_body_sha256: body_hash,
            original_rendered_tokens: rendered_tokens, retained_rendered_tokens: rendered_tokens,
            original_rendered_sha256: rendered_hash.clone(), retained_rendered_sha256: rendered_hash,
            retained: true, truncated: false,
        }
    }).collect()
}

/// Check the declared slot on the final prepared message list and describe
/// the same occurrence under each independent skill and request counting scope.
pub(crate) fn prepared_receipt(
    messages: &[serde_json::Value], fragments: &[PromptFragment], model: &str,
    budget: SkillReattachmentBudget, options: RenderOptions,
) -> anyhow::Result<Option<serde_json::Value>> {
    use crate::uar::runtime::prompt::{PromptSection, Retention};
    let bodies = fragments.iter().filter(|fragment| fragment.section == PromptSection::ActiveSkills &&
        fragment.retention == Retention::Reclaimable).cloned().collect::<Vec<_>>();
    if bodies.is_empty() { return Ok(None); }
    let rendered = render_bounded_bodies(&bodies, model, budget, options)?;
    let slot = insertion_index(messages.len(), messages.last().is_some_and(|msg| msg["role"] == "user"))
        .checked_sub(1).ok_or(super::activation::SkillActivationInvalidated)?;
    anyhow::ensure!(messages[slot]["role"] == "system" && messages[slot]["content"].as_str() == Some(rendered.as_str()),
        super::activation::SkillActivationInvalidated);
    let history: Vec<Message> = serde_json::from_value(serde_json::Value::Array(messages.to_vec()))?;
    for fragment in &bodies {
        let marked = render_with_options(std::slice::from_ref(fragment), options);
        let occurrences = messages.iter().map(|message| {
            let content = &message["content"];
            content.as_str().map_or_else(|| content.as_array().into_iter().flatten()
                .filter_map(|block| block["text"].as_str()).map(|part| part.matches(marked.as_str()).count()).sum(),
                |text| text.matches(marked.as_str()).count())
        }).sum::<usize>();
        anyhow::ensure!(occurrences == 1, SkillWireProjectionInvalid);
    }
    Ok(Some(serde_json::json!({
        "schema_version": 1, "scope": "prepared_request", "model": model, "message_index": slot,
        "count_quality": "approximate", "counting_revision": "token-service-model-estimate-v1",
        "per_skill_tokens": budget.per_skill_tokens, "total_tokens": budget.total_tokens,
        "request_tokens": TokenService::count_messages(model, &history),
        "rendered_tokens": TokenService::count(model, &rendered), "rendered_sha256": digest(&rendered),
        "fragments": fragment_receipts(&bodies, model, options)
    })))
}

#[derive(Debug, thiserror::Error)]
#[error("The provider cannot preserve the admitted skill at its required position")]
pub(crate) struct SkillWireProjectionInvalid;

/// Verify the selected occurrence against the actual provider JSON. The native
/// Messages API puts system blocks before all messages, while generic chat
/// carries the whole sequence in messages. Both orders are inspected as sent.
pub(crate) fn verify_wire_projection(
    source: &[serde_json::Value], slot: usize, expected_digest: &str, bytes: &[u8],
) -> anyhow::Result<()> {
    let body = source.get(slot).and_then(|msg| msg["content"].as_str()).ok_or(SkillWireProjectionInvalid)?;
    anyhow::ensure!(digest(body) == expected_digest, SkillWireProjectionInvalid);
    let wire: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| SkillWireProjectionInvalid)?;
    let messages = wire["messages"].as_array().ok_or(SkillWireProjectionInvalid)?;
    let mut ordered = Vec::new();
    if let Some(system) = wire.get("system").filter(|value| !value.is_null()) {
        match system {
            serde_json::Value::String(text) => ordered.push(("system", vec![text.as_str()])),
            serde_json::Value::Array(blocks) => {
                for block in blocks {
                    ordered.push(("system", vec![block["text"].as_str().ok_or(SkillWireProjectionInvalid)?]));
                }
            }
            _ => return Err(SkillWireProjectionInvalid.into()),
        }
    }
    for message in messages {
        let role = message["role"].as_str().ok_or(SkillWireProjectionInvalid)?;
        let content = &message["content"];
        let texts = content.as_str().map_or_else(|| {
            content.as_array().into_iter().flatten().filter_map(|block| block["text"].as_str()).collect()
        }, |text| vec![text]);
        ordered.push((role, texts));
    }
    anyhow::ensure!(ordered.len() == source.len(), SkillWireProjectionInvalid);
    let (role, texts) = ordered.get(slot).ok_or(SkillWireProjectionInvalid)?;
    anyhow::ensure!(*role == "system" && texts.as_slice() == [body]
        && ordered.iter().flat_map(|(_, texts)| texts).map(|text| text.matches(body).count()).sum::<usize>() == 1,
        SkillWireProjectionInvalid);
    // Check text-bearing context on either side as well as the numeric slot.
    // This also prevents a relocated summary from masquerading as the same slot.
    for (index, message) in source.iter().enumerate() {
        if index == slot { continue; }
        let Some(text) = message["content"].as_str().filter(|text| !text.is_empty()) else { continue };
        let role = message["role"].as_str();
        if !matches!(role, Some("assistant" | "user" | "system")) { continue; }
        anyhow::ensure!(ordered.get(index).is_some_and(|(wire_role, contents)|
            Some(*wire_role) == role && contents.as_slice() == [text]), SkillWireProjectionInvalid);
    }
    Ok(())
}

/// Describe what was included, without exposing the instructions themselves.
pub fn reattach_fragments_with_receipt(
    history: &[Message], bodies: &[PromptFragment], model: &str, context_limit: usize,
    budget: SkillReattachmentBudget, options: RenderOptions,
) -> Result<(Vec<Message>, Vec<PromptFragment>, SkillReattachmentReceipt), SkillBudgetOverflow> {
    let (request, fragments) = reattach_fragments(history, bodies, model, context_limit, budget, options)?;
    let rendered = render_with_options(&fragments, options);
    let entries = fragment_receipts(&fragments, model, options);
    let receipt = SkillReattachmentReceipt {
        schema_version: 1, scope: "initial_assembly", model: model.to_owned(),
        count_quality: "approximate", counting_revision: "token-service-model-estimate-v1",
        per_skill_tokens: budget.per_skill_tokens, total_tokens: budget.total_tokens, context_limit,
        reserve_tokens: 1_000, request_input_limit: context_limit.saturating_sub(1_000),
        history_tokens: TokenService::count_messages(model, history),
        request_tokens: TokenService::count_messages(model, &request),
        rendered_tokens: TokenService::count(model, &rendered), rendered_sha256: digest(&rendered), fragments: entries,
    };
    Ok((request, fragments, receipt))
}

/// A budget refusal precedes publication of any part of the request.
pub fn reattach_fragments(
    history: &[Message], bodies: &[PromptFragment], model: &str, context_limit: usize,
    budget: SkillReattachmentBudget, options: RenderOptions,
) -> Result<(Vec<Message>, Vec<PromptFragment>), SkillBudgetOverflow> {
    let mut request = history.to_vec();
    if !bodies.is_empty() {
        let rendered = render_bounded_bodies(bodies, model, budget, options)?;
        let at = insertion_index(history.len(), history.last().is_some_and(|m| m.role == MessageRole::User));
        request.insert(at, Message {
            role: MessageRole::System,
            content: MessageContent::text(rendered),
            tool_call_id: None, tool_calls: None,
        });
        check_limit("request_input", TokenService::count_messages(model, &request), context_limit.saturating_sub(1_000))?;
    }
    Ok((request, bodies.to_vec()))
}
