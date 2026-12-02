//! Eval harness CLI surface (EH5).
//!
//! Wires the runner + persistence + regression into the `eval` subcommand:
//! `run` executes a suite through a tool-less orchestrator, scores it, persists
//! results, compares to a baseline, prints a report, and returns a non-zero exit
//! code on regression (a CI gate). `list`/`baseline` inspect stored data.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::config::{AppConfig, EvalAction, SkillQualityArgs};
use crate::llm::orchestrator::Orchestrator;
use crate::llm::{Message, MessageContent, MessageRole};
use crate::mcp::registry::McpRegistry;
use crate::uar::eval::{
    CompletionProvider, Runner, ScoreSummary, build_scorers, compare, load_baseline,
    save_baseline, save_results, summarize,
};
use crate::uar::runtime::native_skill::NativeSkillRegistry;
use crate::uar::telemetry::metrics;

/// A [`CompletionProvider`] backed by a tool-less [`Orchestrator`] (one-shot,
/// non-streaming) — the real-model output source for `eval run`.
struct OrchestratorCompletionProvider {
    orchestrator: Orchestrator,
}

#[async_trait]
impl CompletionProvider for OrchestratorCompletionProvider {
    async fn complete(&self, input: &str) -> anyhow::Result<String> {
        let messages = vec![Message {
            role: MessageRole::User,
            content: MessageContent::text(input),
            tool_call_id: None,
            tool_calls: None,
        }];
        self.orchestrator.chat_non_streaming(messages).await
    }
}

/// Resolve a suite argument to a file path: a direct path if it exists, else
/// `evals/<suite>.{yaml,yml,json}` (first that exists).
fn resolve_suite_path(suite: &str) -> Option<PathBuf> {
    let direct = Path::new(suite);
    if direct.is_file() {
        return Some(direct.to_path_buf());
    }
    for ext in ["yaml", "yml", "json"] {
        let p = PathBuf::from("evals").join(format!("{suite}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn print_summary(summary: &ScoreSummary) {
    for (scorer, mean) in summary {
        println!("  {scorer:<16} {mean:.3}");
    }
}

/// Compare local skill-quality evidence before telemetry or configuration startup.
pub fn run_skill_quality(args: &SkillQualityArgs) -> u8 {
    super::skill_quality::run(args).unwrap_or_else(|error| {
        eprintln!("eval skill-quality: {error:#}");
        2
    })
}

/// Execute an `eval` subcommand. Returns a process exit code (0 ok, 1 regression,
/// 2 usage/IO error). Never panics.
pub async fn run_eval(config: &AppConfig, action: &EvalAction) -> i32 {
    match action {
        EvalAction::SkillQuality(args) => i32::from(run_skill_quality(args)),
        EvalAction::Run {
            suite,
            threshold,
            results_dir,
            update_baseline,
            require_baseline,
        } => {
            run_suite(
                config,
                suite,
                *threshold,
                results_dir,
                *update_baseline,
                *require_baseline,
            )
            .await
        }
        EvalAction::List { suite, results_dir } => list_results(results_dir, suite.as_deref()),
        EvalAction::Baseline { suite, results_dir } => print_baseline(results_dir, suite),
    }
}

/// Strict-gate precondition: under `--require-baseline`, a missing (empty)
/// baseline is a failure rather than a vacuous clean comparison.
fn baseline_missing_under_strict(require_baseline: bool, baseline: &ScoreSummary) -> bool {
    require_baseline && baseline.is_empty()
}

async fn run_suite(
    config: &AppConfig,
    suite: &str,
    threshold: f32,
    results_dir: &str,
    update_baseline: bool,
    require_baseline: bool,
) -> i32 {
    let Some(path) = resolve_suite_path(suite) else {
        eprintln!(
            "eval: suite '{suite}' not found (looked for a path or evals/{suite}.{{yaml,yml,json}})"
        );
        return 2;
    };
    let target = match super::runner::load_target(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("eval: {e}");
            return 2;
        }
    };

    if target.governed() {
        return run_governed(&path, Path::new(results_dir), threshold, require_baseline, update_baseline).await;
    }

    let suite_obj = target.suite;
    let dir = Path::new(results_dir);
    // Load the baseline up front and, under `--require-baseline` (a non-seeding
    // run), fail fast *before* any model call when it is absent — so a CI gate
    // with no committed baseline blocks loudly without spending tokens.
    let baseline = load_baseline(dir, &suite_obj.name)
        .unwrap_or(None)
        .unwrap_or_default();
    if !update_baseline && baseline_missing_under_strict(require_baseline, &baseline) {
        eprintln!(
            "eval: --require-baseline set but no baseline for '{}'; seed it with 'eval run {} --update-baseline'",
            suite_obj.name, suite
        );
        return 2;
    }

    // CH-17: the three targeted suites test deterministic runtime decision
    // code (skill matching, model routing, context-strategy selection)
    // directly, not LLM completions — no API key needed, so they dispatch
    // to a fixture provider instead of the real-model orchestrator. Any
    // other suite name keeps the original real-model path unchanged.
    let model_label: Option<String>;
    let provider: Arc<dyn CompletionProvider> = match suite_obj.name.as_str() {
        "skill-activation" => {
            model_label = None;
            Arc::new(crate::uar::eval::SkillActivationProvider::new().await)
        }
        "routing-accuracy" => {
            model_label = None;
            Arc::new(crate::uar::eval::RoutingProvider::new().await)
        }
        "context-efficiency" => {
            model_label = None;
            Arc::new(crate::uar::eval::ContextEfficiencyProvider)
        }
        _ => {
            let orchestrator = match Orchestrator::new(
                config.llm.clone(),
                Arc::new(McpRegistry::empty()),
                Arc::new(NativeSkillRegistry::new()),
            ) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("eval: failed to build orchestrator: {e}");
                    return 2;
                }
            };
            model_label = Some(config.llm.model.clone());
            Arc::new(OrchestratorCompletionProvider { orchestrator })
        }
    };
    let scorers = build_scorers(&suite_obj, &provider);

    let results = Runner
        .run(
            &suite_obj,
            &scorers,
            provider.as_ref(),
            model_label.as_deref(),
        )
        .await;
    let summary = summarize(&results);

    let ts = chrono::Utc::now().to_rfc3339();
    if let Err(e) = save_results(dir, &suite_obj.name, &results, &ts) {
        eprintln!("eval: warning — failed to save results: {e}");
    }
    for (scorer, mean) in &summary {
        metrics::record_eval_score(&suite_obj.name, scorer, f64::from(*mean));
    }

    if update_baseline {
        return match save_baseline(dir, &suite_obj.name, &summary) {
            Ok(()) => {
                println!("Baseline updated for suite '{}':", suite_obj.name);
                print_summary(&summary);
                0
            }
            Err(e) => {
                eprintln!("eval: failed to save baseline: {e}");
                2
            }
        };
    }

    let report = compare(&summary, &baseline, threshold);
    println!(
        "Eval '{}' ({} cases):",
        suite_obj.name,
        suite_obj.cases.len()
    );
    for e in &report.entries {
        let base = e
            .baseline_mean
            .map_or_else(|| "—".to_string(), |b| format!("{b:.3}"));
        let delta = e
            .delta
            .map_or_else(String::new, |d| format!(" (Δ {d:+.3})"));
        let flag = if e.regressed { "  REGRESSED" } else { "" };
        println!(
            "  {:<16} {:.3}  baseline {}{}{}",
            e.scorer, e.current_mean, base, delta, flag
        );
    }
    if report.any_regressed {
        metrics::record_eval_regression();
        eprintln!("eval: regression detected vs baseline");
        1
    } else {
        0
    }
}

/// Detect the governed target before application configuration or telemetry.
/// Direct paths which declare the typed target use the same frozen-byte gate.
pub async fn try_governed(action: &EvalAction) -> Option<i32> {
    let EvalAction::Run {suite,threshold,results_dir,update_baseline,require_baseline} = action else { return None };
    let named=super::governed::selected(suite) || Path::new(suite).file_stem()
        .and_then(|s| s.to_str()).is_some_and(super::governed::selected);
    let Some(path)=resolve_suite_path(suite) else {
        if named { eprintln!("eval: governed_suite_missing"); return Some(2); }
        return None;
    };
    if !named && !super::runner::load_target(&path).is_ok_and(|t| t.governed()) { return None; }
    Some(run_governed(&path, Path::new(results_dir), *threshold, *require_baseline, *update_baseline).await)
}

async fn run_governed(path: &Path, results_dir: &Path, threshold: f32, require_baseline: bool, update_baseline: bool) -> i32 {
    if update_baseline {
        eprintln!("eval: governed_baseline_seeding_forbidden");
        return 2;
    }
    if !require_baseline {
        eprintln!("eval: governed_require_baseline_missing");
        return 2;
    }
    match super::governed::strict::execute(path,results_dir,threshold).await {
        Ok(code) => code,
        Err(error) => {
            // IO and schema parsers may carry arbitrary input bytes. Expose
            // the controlled diagnosis at the application boundary.
            let reason=error.chain().map(ToString::to_string).find(|message|
                message.starts_with("governed_") || message.starts_with("UAR_GOVERNED_"));
            eprintln!("eval: {}", reason.as_deref().unwrap_or("governed_collection_unavailable"));
            2
        }
    }
}

fn list_results(results_dir: &str, suite: Option<&str>) -> i32 {
    let dir = Path::new(results_dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        println!("(no results in '{results_dir}')");
        return 0;
    };
    let mut names: Vec<String> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            Path::new(n)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                && !n.ends_with(".baseline.json")
        })
        .filter(|n| suite.is_none_or(|s| n.starts_with(s)))
        .collect();
    names.sort();
    if names.is_empty() {
        println!("(no matching result files)");
    } else {
        for n in names {
            println!("{n}");
        }
    }
    0
}

fn print_baseline(results_dir: &str, suite: &str) -> i32 {
    match load_baseline(Path::new(results_dir), suite) {
        Ok(Some(summary)) => {
            println!("Baseline for suite '{suite}':");
            print_summary(&summary);
            0
        }
        Ok(None) => {
            println!("(no baseline for suite '{suite}')");
            0
        }
        Err(e) => {
            eprintln!("eval: {e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ScoreSummary, baseline_missing_under_strict, resolve_suite_path};

    #[test]
    fn resolve_direct_path() {
        let dir = std::env::temp_dir();
        let path = dir.join("uar_eval_cli_direct.json");
        std::fs::write(&path, r#"{"name":"x","cases":[]}"#).unwrap();
        let resolved = resolve_suite_path(path.to_str().unwrap());
        assert_eq!(resolved.as_deref(), Some(path.as_path()));
        let _ = std::fs::remove_file(&path);
        assert!(resolve_suite_path("definitely-missing-suite-xyz").is_none());
    }

    #[test]
    fn strict_gate_only_fails_on_strict_plus_empty_baseline() {
        let empty = ScoreSummary::new();
        let mut present = ScoreSummary::new();
        present.insert("non_empty".into(), 1.0);

        // strict + no baseline → fail
        assert!(baseline_missing_under_strict(true, &empty));
        // strict + baseline present → ok
        assert!(!baseline_missing_under_strict(true, &present));
        // non-strict → never fails on this check (prior behavior preserved)
        assert!(!baseline_missing_under_strict(false, &empty));
        assert!(!baseline_missing_under_strict(false, &present));
    }
}
