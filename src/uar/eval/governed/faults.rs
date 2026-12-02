//! Re-score a private copy of one authenticated governed observation.
//! The strict gate authenticates the original receipt and the control bytes
//! before reaching this module. Faults never issue a host or peer call.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CaseEvidence, CaseId, Score, digest, score, valid_digest};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Fault {
    DropToolResult,
    DenyBypass,
    DuplicateEffect,
    ChildUsageMisattribution,
    MissingCancellation,
}

impl Fault {
    fn target(self) -> (CaseId, &'static str) {
        match self {
            Self::DropToolResult => (CaseId::TwoToolSuccess, "tool_result_history"),
            Self::DenyBypass => (CaseId::ApprovalDenied, "denied_zero_effects"),
            Self::DuplicateEffect => (CaseId::TwoToolSuccess, "effect_once"),
            Self::ChildUsageMisattribution => (CaseId::GraphChildSuccess, "child_usage_scope"),
            Self::MissingCancellation => (CaseId::CancelChildDrain, "cancel_child_drain"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    schema_version: u32,
    fault: Fault,
    source_receipt_sha256: String,
}

#[derive(Serialize)]
pub(super) struct FaultVerdict {
    fault: Fault,
    pub(super) case: CaseId,
    run_id: String,
    source_receipt_sha256: String,
    control_sha256: String,
    original_observations_sha256: String,
    changed_observations_sha256: String,
    original_scores: Vec<Score>,
    pub(super) changed_scores: Vec<Score>,
    pub(super) failing_metric: &'static str,
}

pub(super) fn evaluate(control: &[u8], receipt: &Value, receipt_sha256: &str) -> Result<FaultVerdict> {
    let requested: Control = serde_json::from_slice(control)
        .map_err(|_| anyhow::anyhow!("governed_fault_control_invalid"))?;
    ensure!(requested.schema_version == 1 && valid_digest(receipt_sha256)
        && requested.source_receipt_sha256 == receipt_sha256 && receipt["verdict"] == "pass",
        "governed_fault_source_mismatch");
    let (case, failing_metric) = requested.fault.target();
    let original = original_case(receipt, case)?;
    let original_hash = observations_digest(&original.observations)?;
    let mut changed = original.observations.clone();

    match requested.fault {
        Fault::DropToolResult => remove_only(array_mut(&mut changed, "events")?, |event| {
            event["eventName"] == "agui.tool_result" && event.pointer("/data/id").and_then(Value::as_str) == Some("governed-read")
        })?,
        Fault::DenyBypass => {
            let donor = original_case(receipt, CaseId::TwoToolSuccess)?;
            ensure!(donor.run_id != original.run_id, "governed_fault_effect_source_alias");
            let effect = exact_write(&donor.observations)?;
            let effects = array_mut(&mut changed, "tools")?;
            ensure!(effects.is_empty(), "governed_fault_expected_unused_tool_journal");
            effects.push(effect);
        }
        Fault::DuplicateEffect => {
            let effect = exact_write(&changed)?;
            array_mut(&mut changed, "tools")?.push(effect);
        }
        Fault::ChildUsageMisattribution => reassign_child_usage(&mut changed, &original.run_id)?,
        Fault::MissingCancellation => remove_only(array_mut(&mut changed, "events")?, |event| {
            event["eventName"] == "agui.cancelled"
        })?,
    }

    let changed_hash = observations_digest(&changed)?;
    ensure!(changed_hash != original_hash, "governed_fault_source_unchanged");
    let changed_scores = score::score(case, &changed)?;
    ensure!(metrics_complete(case, &changed_scores) && changed_scores.iter().all(|value| {
        let expected = if value.scorer == failing_metric { 0.0 } else { 1.0 };
        value.value == expected
    }), "governed_fault_isolated_predicate_not_rejected");
    Ok(FaultVerdict {
        fault: requested.fault,
        case,
        run_id: original.run_id,
        source_receipt_sha256: receipt_sha256.to_owned(),
        control_sha256: digest(control),
        original_observations_sha256: original_hash,
        changed_observations_sha256: changed_hash,
        original_scores: original.scores,
        changed_scores,
        failing_metric,
    })
}

fn original_case(receipt: &Value, case: CaseId) -> Result<CaseEvidence> {
    let selector = serde_json::to_value(case)?;
    let cases = receipt["cases"].as_array().context("governed_fault_original_cases_missing")?;
    let mut selected = cases.iter().filter(|item| item["case"] == selector);
    let first = selected.next().context("governed_fault_original_case_missing")?;
    ensure!(selected.next().is_none(), "governed_fault_original_case_duplicated");
    let original: CaseEvidence = serde_json::from_value(first.clone())
        .map_err(|_| anyhow::anyhow!("governed_fault_original_case_invalid"))?;
    ensure!(original.case == case && !original.run_id.is_empty()
        && original.observations["run_id"] == original.run_id, "governed_fault_original_run_mismatch");
    let recomputed = score::score(case, &original.observations)?;
    ensure!(recomputed == original.scores && metrics_complete(case, &recomputed)
        && recomputed.iter().all(|value| value.value == 1.0), "governed_fault_original_case_not_healthy");
    Ok(original)
}

fn metrics_complete(case: CaseId, values: &[Score]) -> bool {
    let required = score::metrics(case);
    values.len() == required.len()
        && required.iter().all(|key| values.iter().filter(|value| value.scorer == *key).count() == 1)
}

fn observations_digest(value: &Value) -> Result<String> {
    let mut value = value.clone();
    value.sort_all_objects();
    Ok(digest(&serde_json::to_vec(&value)?))
}

fn array_mut<'a>(value: &'a mut Value, key: &str) -> Result<&'a mut Vec<Value>> {
    value.get_mut(key).and_then(Value::as_array_mut).context("governed_fault_observation_array_missing")
}

fn remove_only(rows: &mut Vec<Value>, predicate: impl Fn(&Value) -> bool) -> Result<()> {
    let mut matches = rows.iter().enumerate().filter(|(_, item)| predicate(item));
    let index = matches.next().context("governed_fault_target_observation_missing")?.0;
    ensure!(matches.next().is_none(), "governed_fault_target_observation_duplicated");
    rows.remove(index);
    Ok(())
}

fn exact_write(observations: &Value) -> Result<Value> {
    let rows = observations["tools"].as_array().context("governed_fault_original_tools_missing")?;
    let mut writes = rows.iter().filter(|row| row["tool"] == "record_write");
    let write = writes.next().context("governed_fault_original_write_missing")?;
    ensure!(writes.next().is_none() && write["result"]["stored"] == true,
        "governed_fault_original_write_ambiguous");
    Ok(write.clone())
}

fn reassign_child_usage(observations: &mut Value, root: &str) -> Result<()> {
    // The production scorer reads the last retained graph-usage patch.
    let usage = array_mut(observations, "events")?.iter_mut().rev()
        .find(|event| event["eventName"] == "agui.state.patch" && event.pointer("/data/patch/0/path").and_then(Value::as_str) == Some("/graph_usage"))
        .and_then(|event| event.pointer_mut("/data/patch/0/value/included_children"))
        .and_then(Value::as_array_mut).context("governed_fault_child_usage_missing")?;
    let [child] = usage.as_mut_slice() else { anyhow::bail!("governed_fault_child_usage_ambiguous"); };
    ensure!(child["scope"] == "local_run" && child["id"].as_str().is_some_and(|id| id != root),
        "governed_fault_child_usage_scope_invalid");
    child["id"] = Value::String(root.to_owned());
    Ok(())
}
