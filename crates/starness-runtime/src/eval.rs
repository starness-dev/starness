//! Live, budgeted evaluation runner for `@starness/eval` suites (`starness eval`).
//!
//! Runs real (or injected) [`StarnessActor`] trials across inline, JSONL, or Harbor task
//! datasets, grades each trial with deterministic Starlark, `@starness/decide`, or `@starness/llm`
//! judges, and emits Harbor-compatible `reward.json` + ATIF `trajectory.json` artifacts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::values::{OwnedFrozenValue, Value as StarlarkVal};
use starness_ir::{BudgetDef, BudgetExceededAction, BudgetOverride, BuiltinService};
use starness_starlark::{
    CompiledChart, CompiledEvalSuite, EvalCaseSpec, EvalDatasetSpec, EvalEventStep,
    EvalGraderSpec, alloc_plain_json,
};
use tokio::sync::Semaphore;

use crate::atif::{AtifExportMeta, AtifTrajectory, trace_records_to_atif};
use crate::exec_ctx::{ExecCtx, InvokeMeta};
use crate::headless::HEADLESS_SCHEMA_VERSION;
use crate::trace::TraceEvent;
use crate::{HostCallbacks, StarnessActor, UsageTracker, active_states_have_autonomous_work};

fn default_schema_version() -> u32 {
    HEADLESS_SCHEMA_VERSION
}

/// Structured record of a failed tool or service invocation within an eval trial.
///
/// Populated from `TraceEvent::ServiceFinished` records where either `ok == false` or the
/// service output contains `"is_error": true` (for example MCP tool error responses).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredToolError {
    pub tool: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

/// Runtime options for executing a [`CompiledEvalSuite`].
#[derive(Clone, Default)]
pub struct EvalRunOptions {
    /// Only run cases whose name or tags contain this substring.
    pub filter: Option<String>,
    /// Override `trials` declared in the suite.
    pub trials_override: Option<u32>,
    /// Override `concurrency` declared in the suite.
    pub concurrency_override: Option<usize>,
    /// Override suite-level USD cap.
    pub max_cost_usd_override: Option<f64>,
    /// Override per-trial USD cap.
    pub trial_max_cost_usd_override: Option<f64>,
    /// JSON object merged into every case's context (for model A/B tests and GEPA candidates).
    pub context_override: Option<Value>,
    /// Optional output directory for Harbor-compatible job artifacts (`summary.json`, ATIF, `reward.json`).
    pub output_dir: Option<PathBuf>,
    /// Optional per-trial timeout in seconds (defaults to 300s).
    pub trial_timeout_secs: Option<u64>,
    /// Optional custom callbacks factory (defaults to [`HostCallbacks::with_builtins`]).
    pub callbacks_factory: Option<Arc<dyn Fn() -> HostCallbacks + Send + Sync>>,
}

/// Result of one grader on one trial.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraderOutcome {
    pub name: String,
    pub score: f64,
    pub weight: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub feedback: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result of a single `(case, attempt)` trial.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalTrialReport {
    pub case_name: String,
    pub attempt: u32,
    pub final_state: String,
    pub final_states: Vec<String>,
    pub status: String,
    pub score: f64,
    pub passed: bool,
    pub duration_ms: u64,
    pub cost_usd: f64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub rewards: BTreeMap<String, f64>,
    pub graders: Vec<GraderOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub skipped_budget: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub service_error_counts: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub service_error_samples: BTreeMap<String, String>,
    #[serde(default)]
    pub tool_errors: Vec<StructuredToolError>,
    #[serde(default)]
    pub atif_path: Option<String>,
}

/// Per-case aggregate across all `trials` attempts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCaseSummary {
    pub case_name: String,
    pub attempts: u32,
    pub mean_score: f64,
    pub pass_rate: f64,
    pub pass_at_k: bool,
    pub mean_cost_usd: f64,
    pub mean_duration_ms: u64,
    pub grader_means: BTreeMap<String, f64>,
}

/// Top-level machine-readable summary report (`summary.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalSuiteReport {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub suite_name: String,
    pub machine_id: String,
    pub total_cases: usize,
    pub trials_per_case: u32,
    pub total_trials: usize,
    pub completed_trials: usize,
    pub skipped_budget_trials: usize,
    pub mean_score: f64,
    pub pass_rate: f64,
    pub total_cost_usd: f64,
    pub mean_cost_usd: f64,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    pub mean_duration_ms: u64,
    pub grader_means: BTreeMap<String, f64>,
    pub cases: Vec<EvalCaseSummary>,
    pub trials: Vec<EvalTrialReport>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub service_error_counts: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub service_error_samples: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
}

/// Diff between a current [`EvalSuiteReport`] and a baseline `summary.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalComparison {
    pub baseline_suite: String,
    pub current_suite: String,
    pub mean_score_delta: f64,
    pub pass_rate_delta: f64,
    pub total_cost_usd_delta: f64,
    pub mean_duration_ms_delta: i64,
    pub case_deltas: BTreeMap<String, f64>,
}

/// Computes a structured comparison between a baseline and current [`EvalSuiteReport`].
pub fn compare_eval_reports(
    baseline: &EvalSuiteReport,
    current: &EvalSuiteReport,
) -> EvalComparison {
    let base_cases: BTreeMap<&str, f64> = baseline
        .cases
        .iter()
        .map(|c| (c.case_name.as_str(), c.mean_score))
        .collect();
    let mut case_deltas = BTreeMap::new();
    for c in &current.cases {
        if let Some(prev) = base_cases.get(c.case_name.as_str()) {
            case_deltas.insert(c.case_name.clone(), c.mean_score - prev);
        }
    }
    EvalComparison {
        baseline_suite: baseline.suite_name.clone(),
        current_suite: current.suite_name.clone(),
        mean_score_delta: current.mean_score - baseline.mean_score,
        pass_rate_delta: current.pass_rate - baseline.pass_rate,
        total_cost_usd_delta: current.total_cost_usd - baseline.total_cost_usd,
        mean_duration_ms_delta: current.mean_duration_ms as i64 - baseline.mean_duration_ms as i64,
        case_deltas,
    }
}

/// Harbor task metadata kept separate from `expected` assertions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborCaseMeta {
    pub task_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<PathBuf>,
}

/// Resolved runtime eval case across inline, JSONL, and Harbor datasets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCase {
    pub name: String,
    pub context: Value,
    #[serde(default)]
    pub events: Vec<EvalEventStep>,
    #[serde(default)]
    pub expected: Value,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harbor: Option<HarborCaseMeta>,
}

impl From<EvalCaseSpec> for EvalCase {
    fn from(spec: EvalCaseSpec) -> Self {
        Self {
            name: spec.name,
            context: spec.context,
            events: spec.events,
            expected: spec.expected,
            tags: spec.tags,
            harbor: None,
        }
    }
}

/// Resolves all [`EvalCase`]s from a compiled eval suite's dataset (inline, JSONL, or Harbor).
pub fn resolve_eval_cases(suite: &CompiledEvalSuite) -> anyhow::Result<Vec<EvalCase>> {
    match &suite.spec.dataset {
        EvalDatasetSpec::Inline(cases) => Ok(cases.iter().cloned().map(EvalCase::from).collect()),
        EvalDatasetSpec::Jsonl {
            path,
            instruction_key,
        } => {
            let resolved = resolve_relative_path(suite.base_dir.as_deref(), path);
            load_jsonl_cases(&resolved, instruction_key.as_deref())
        }
        EvalDatasetSpec::Harbor {
            path,
            context_key,
            event,
            event_field,
        } => {
            let resolved = resolve_relative_path(suite.base_dir.as_deref(), path);
            load_harbor_cases(&resolved, context_key, event.as_deref(), event_field)
        }
    }
}

fn resolve_relative_path(base_dir: Option<&Path>, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(base) = base_dir {
        base.join(p)
    } else {
        p.to_path_buf()
    }
}

fn load_jsonl_cases(path: &Path, instruction_key: Option<&str>) -> anyhow::Result<Vec<EvalCase>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read JSONL dataset `{}`", path.display()))?;
    let mut cases = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).with_context(|| {
            format!(
                "invalid JSON on line {} of `{}`",
                idx + 1,
                path.display()
            )
        })?;
        let obj = val.as_object().ok_or_else(|| {
            anyhow::anyhow!(
                "JSONL row {} in `{}` must be a JSON object",
                idx + 1,
                path.display()
            )
        })?;
        let name = obj
            .get("name")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("case_{}", idx + 1));

        let context = if let Some(inp) = obj.get("input") {
            inp.clone()
        } else if let Some(ctx) = obj.get("context") {
            ctx.clone()
        } else if let Some(key) = instruction_key {
            let mut m = Map::new();
            if let Some(v) = obj.get(key) {
                m.insert(key.to_owned(), v.clone());
            }
            Value::Object(m)
        } else {
            let mut m = obj.clone();
            m.remove("name");
            m.remove("id");
            m.remove("expected");
            m.remove("events");
            m.remove("tags");
            Value::Object(m)
        };

        let expected = obj
            .get("expected")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));

        let mut events = Vec::new();
        if let Some(arr) = obj.get("events").and_then(Value::as_array) {
            for ev in arr {
                if let Some(ev_name) = ev.get("event").and_then(Value::as_str) {
                    events.push(EvalEventStep {
                        event: ev_name.to_owned(),
                        payload: ev.get("payload").cloned().unwrap_or(Value::Null),
                    });
                }
            }
        }

        let tags = obj
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        cases.push(EvalCase {
            name,
            context,
            events,
            expected,
            tags,
            harbor: None,
        });
    }
    Ok(cases)
}

fn load_harbor_cases(
    root: &Path,
    context_key: &str,
    event: Option<&str>,
    event_field: &str,
) -> anyhow::Result<Vec<EvalCase>> {
    if !root.exists() {
        bail!("Harbor dataset path `{}` does not exist", root.display());
    }

    let mut task_dirs = Vec::new();
    if root.join("instruction.md").is_file() {
        task_dirs.push(root.to_path_buf());
    } else if root.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(root)
            .with_context(|| format!("failed to read Harbor dataset dir `{}`", root.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir() && p.join("instruction.md").is_file())
            .collect();
        entries.sort();
        task_dirs.extend(entries);
    }

    let mut cases = Vec::with_capacity(task_dirs.len());
    for dir in task_dirs {
        let instruction = std::fs::read_to_string(dir.join("instruction.md")).with_context(|| {
            format!(
                "failed to read `{}`",
                dir.join("instruction.md").display()
            )
        })?;
        let dir_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("task")
            .to_owned();

        let (task_name, tags) = parse_harbor_task_toml(&dir.join("task.toml"), &dir_name);

        let mut ctx_map = Map::new();
        let mut events = Vec::new();
        if let Some(ev_name) = event {
            let mut payload = Map::new();
            payload.insert(event_field.to_owned(), Value::String(instruction));
            events.push(EvalEventStep {
                event: ev_name.to_owned(),
                payload: Value::Object(payload),
            });
        } else {
            ctx_map.insert(context_key.to_owned(), Value::String(instruction));
        }

        let test_sh = dir.join("tests/test.sh");
        let verifier = test_sh.is_file().then_some(test_sh);

        cases.push(EvalCase {
            name: task_name,
            context: Value::Object(ctx_map),
            events,
            expected: Value::Object(Map::new()),
            tags,
            harbor: Some(HarborCaseMeta {
                task_dir: dir,
                verifier,
            }),
        });
    }

    Ok(cases)
}

/// Lightweight parser for `[task] name` and `[metadata] tags` in a Harbor `task.toml`
/// without requiring an external TOML crate.
fn parse_harbor_task_toml(path: &Path, fallback_name: &str) -> (String, Vec<String>) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (fallback_name.to_owned(), Vec::new());
    };
    let mut section = String::new();
    let mut name = fallback_name.to_owned();
    let mut tags = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed[1..trimmed.len() - 1].trim().to_owned();
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.split('#').next().unwrap_or("").trim();
        if section == "task" && key == "name" {
            let unquoted = val.trim_matches('"').trim_matches('\'');
            if !unquoted.is_empty() {
                name = unquoted.to_owned();
            }
        } else if section == "metadata"
            && key == "tags"
            && val.starts_with('[')
            && val.ends_with(']')
        {
            for item in val[1..val.len() - 1].split(',') {
                let t = item.trim().trim_matches('"').trim_matches('\'');
                if !t.is_empty() {
                    tags.push(t.to_owned());
                }
            }
        }
    }

    (name, tags)
}

/// Executes a compiled `@starness/eval` suite and returns the full [`EvalSuiteReport`].
pub async fn run_eval_suite(
    suite: &CompiledEvalSuite,
    options: &EvalRunOptions,
) -> anyhow::Result<EvalSuiteReport> {
    let mut cases = resolve_eval_cases(suite)?;
    if let Some(filter) = options.filter.as_deref() {
        let needle = filter.to_ascii_lowercase();
        cases.retain(|c| {
            c.name.to_ascii_lowercase().contains(&needle)
                || c.tags.iter().any(|t| t.to_ascii_lowercase().contains(&needle))
        });
    }

    let trials_per_case = options.trials_override.unwrap_or(suite.spec.trials).max(1);
    let concurrency = options
        .concurrency_override
        .unwrap_or(suite.spec.concurrency)
        .max(1);
    let suite_max_cost = options.max_cost_usd_override.or(suite.spec.max_cost_usd);
    let trial_max_cost = options
        .trial_max_cost_usd_override
        .or(suite.spec.trial_max_cost_usd);
    let timeout = Duration::from_secs(options.trial_timeout_secs.unwrap_or(300));

    let suite_name = suite
        .spec
        .name
        .clone()
        .unwrap_or_else(|| suite.chart.ir.id.clone());

    if let Some(out_dir) = &options.output_dir {
        std::fs::create_dir_all(out_dir).with_context(|| {
            format!("failed to create eval output dir `{}`", out_dir.display())
        })?;
    }

    let sem = Arc::new(Semaphore::new(concurrency));
    let suite_usage = Arc::new(UsageTracker::new(suite_max_cost.map(|cap| BudgetDef {
        max_cost_usd: Some(cap),
        on_exceeded: BudgetExceededAction::Fail,
        ..BudgetDef::default()
    })));
    let suite_arc = Arc::new(suite.clone());
    let options_arc = Arc::new(options.clone());

    let mut handles = Vec::new();
    for case in &cases {
        for attempt in 1..=trials_per_case {
            let sem = Arc::clone(&sem);
            let suite_usage = Arc::clone(&suite_usage);
            let suite_arc = Arc::clone(&suite_arc);
            let options_arc = Arc::clone(&options_arc);
            let case_clone = case.clone();

            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.expect("semaphore open");
                if suite_usage.check_before_invoke().is_err() {
                    return EvalTrialReport {
                        case_name: case_clone.name,
                        attempt,
                        final_state: String::new(),
                        final_states: Vec::new(),
                        status: "skipped_budget".to_owned(),
                        score: 0.0,
                        passed: false,
                        duration_ms: 0,
                        cost_usd: 0.0,
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        cached_tokens: 0,
                        rewards: BTreeMap::new(),
                        graders: Vec::new(),
                        error: Some("skipped: suite max_cost_usd budget reached".to_owned()),
                        skipped_budget: true,
                        service_error_counts: BTreeMap::new(),
                        service_error_samples: BTreeMap::new(),
                        tool_errors: Vec::new(),
                        atif_path: None,
                    };
                }

                run_single_trial(
                    &suite_arc,
                    &case_clone,
                    attempt,
                    trial_max_cost,
                    Arc::clone(&suite_usage),
                    timeout,
                    &options_arc,
                )
                .await
            }));
        }
    }

    let mut trial_reports = Vec::with_capacity(handles.len());
    for h in handles {
        trial_reports.push(h.await.context("eval trial task panicked")?);
    }

    let report = aggregate_suite_report(
        suite_name,
        suite.chart.ir.id.clone(),
        &cases,
        trials_per_case,
        trial_reports,
        options.output_dir.as_deref(),
    );

    if let Some(out_dir) = &options.output_dir {
        let summary_path = out_dir.join("summary.json");
        let json_str = serde_json::to_string_pretty(&report)?;
        std::fs::write(&summary_path, json_str)
            .with_context(|| format!("failed to write `{}`", summary_path.display()))?;
    }

    Ok(report)
}

async fn run_single_trial(
    suite: &CompiledEvalSuite,
    case: &EvalCase,
    attempt: u32,
    trial_max_cost: Option<f64>,
    suite_usage: Arc<UsageTracker>,
    timeout: Duration,
    options: &EvalRunOptions,
) -> EvalTrialReport {
    let started = Instant::now();

    let mut trial_chart: CompiledChart = suite.chart.clone();
    let initial_ctx_res = if suite.chart.context_init_callable.is_some() {
        let merged_input = merge_context(
            &Value::Object(Map::new()),
            &case.context,
            options.context_override.as_ref(),
        );
        crate::eval_initial_context_for_input(&suite.chart, Some(&merged_input))
    } else {
        Ok(merge_context(
            &trial_chart.ir.context,
            &case.context,
            options.context_override.as_ref(),
        ))
    };
    match initial_ctx_res {
        Ok(ctx) => trial_chart.ir.context = ctx,
        Err(err) => {
            return EvalTrialReport {
                case_name: case.name.clone(),
                attempt,
                final_state: String::new(),
                final_states: Vec::new(),
                status: "error".to_owned(),
                score: 0.0,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                cost_usd: 0.0,
                prompt_tokens: 0,
                completion_tokens: 0,
                cached_tokens: 0,
                rewards: BTreeMap::new(),
                graders: Vec::new(),
                error: Some(format!("invalid trial input: {err:#}")),
                skipped_budget: false,
                service_error_counts: BTreeMap::new(),
                service_error_samples: BTreeMap::new(),
                tool_errors: Vec::new(),
                atif_path: None,
            };
        }
    }

    let mut callbacks = match &options.callbacks_factory {
        Some(f) => f(),
        None => HostCallbacks::with_builtins(),
    };
    if let Some(cap) = trial_max_cost {
        callbacks = callbacks.with_budget_override(BudgetOverride {
            max_cost_usd: Some(cap),
            ..BudgetOverride::default()
        });
    }

    let actor = match StarnessActor::spawn_with_parent_usage(
        &trial_chart,
        callbacks,
        Some(suite_usage),
    ) {
        Ok(a) => a,
        Err(err) => {
            return EvalTrialReport {
                case_name: case.name.clone(),
                attempt,
                final_state: String::new(),
                final_states: Vec::new(),
                status: "error".to_owned(),
                score: 0.0,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                cost_usd: 0.0,
                prompt_tokens: 0,
                completion_tokens: 0,
                cached_tokens: 0,
                rewards: BTreeMap::new(),
                graders: Vec::new(),
                error: Some(format!("failed to spawn actor: {err}")),
                skipped_budget: false,
                service_error_counts: BTreeMap::new(),
                service_error_samples: BTreeMap::new(),
                tool_errors: Vec::new(),
                atif_path: None,
            };
        }
    };

    let mut run_error: Option<String> = None;

    // Wait for any initial-state autonomous invoke to settle before sending scripted events.
    if !case.events.is_empty()
        && !actor.is_done()
        && active_states_have_autonomous_work(&trial_chart.ir, &actor.active_states())
        && wait_until_quiescent_or_done(&actor, &trial_chart, timeout)
            .await
            .is_err()
    {
        run_error = Some(format!("trial timed out after {}s", timeout.as_secs()));
    }

    // Drive scripted events if the case defines them (for interactive workflows).
    if run_error.is_none() {
        for ev in &case.events {
            if actor.is_done() {
                break;
            }
            let send_res = if ev.payload.is_null() {
                actor.send(&ev.event).await
            } else {
                actor.send_with_payload(&ev.event, ev.payload.clone()).await
            };
            if let Err(e) = send_res {
                run_error = Some(format!("failed to send event `{}`: {e}", ev.event));
                break;
            }
            // Let any autonomous invoked work settle before the next scripted event.
            if wait_until_quiescent_or_done(&actor, &trial_chart, timeout)
                .await
                .is_err()
            {
                run_error = Some(format!("trial timed out after {}s", timeout.as_secs()));
                break;
            }
        }
    }

    // If still running autonomous work, wait for completion up to timeout.
    if run_error.is_none()
        && !actor.is_done()
        && active_states_have_autonomous_work(&trial_chart.ir, &actor.active_states())
    {
        match tokio::time::timeout(timeout, actor.wait_done()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => run_error = Some(e.to_string()),
            Err(_) => run_error = Some(format!("trial timed out after {}s", timeout.as_secs())),
        }
    }

    let duration_ms = started.elapsed().as_millis() as u64;
    let final_states = actor.active_states();
    let final_state = final_states.first().cloned().unwrap_or_default();
    let status = if run_error.is_some() {
        "error".to_owned()
    } else if actor.is_done() {
        "done".to_owned()
    } else {
        "quiescent".to_owned()
    };
    let final_context = actor.context().await.unwrap_or(Value::Null);
    let final_output = actor.output();
    let hub = actor.trace_hub();
    let pre_grade_usage = actor.usage_report();

    let run_view = json!({
        "case_name": case.name,
        "attempt": attempt,
        "final_state": final_state,
        "final_states": final_states,
        "status": status,
        "context": final_context,
        "output": final_output,
        "error": run_error,
        "expected": case.expected,
        "duration_ms": duration_ms,
        "cost_usd": pre_grade_usage.totals.metered_cost_usd,
        "tokens": {
            "input": pre_grade_usage.totals.tokens.input_tokens,
            "output": pre_grade_usage.totals.tokens.output_tokens,
            "cached": pre_grade_usage.totals.tokens.cache_read_tokens.unwrap_or(0),
            "total": pre_grade_usage.totals.tokens.total_tokens,
        }
    });

    let mut grader_outcomes = Vec::with_capacity(suite.spec.graders.len());
    let mut rewards = BTreeMap::new();
    let mut feedback_map = BTreeMap::new();

    for (idx, grader) in suite.spec.graders.iter().enumerate() {
        let outcome = evaluate_grader(grader, &suite.callbacks, &run_view, &hub, idx).await;
        rewards.insert(outcome.name.clone(), outcome.score);
        if !outcome.feedback.is_empty() {
            feedback_map.insert(outcome.name.clone(), outcome.feedback.clone());
        } else if let Some(err) = &outcome.error {
            feedback_map.insert(outcome.name.clone(), format!("ERROR: {err}"));
        }
        grader_outcomes.push(outcome);
    }

    let usage = actor.usage_report();
    let service_error_counts = hub.service_error_counts();
    let service_error_samples = hub.service_error_samples();
    hub.close();
    let trace_records = hub.history();

    let atif = trace_records_to_atif(
        &trace_records,
        Some(&usage),
        &AtifExportMeta {
            session_id: Some(format!("{}_attempt_{}", case.name, attempt)),
            ..Default::default()
        },
    );

    let composite_score = if grader_outcomes.is_empty() {
        if run_error.is_none() && status == "done" {
            1.0
        } else {
            0.0
        }
    } else {
        let total_w: f64 = grader_outcomes.iter().map(|g| g.weight).sum();
        let weighted: f64 = grader_outcomes.iter().map(|g| g.score * g.weight).sum();
        if total_w > 0.0 { weighted / total_w } else { 0.0 }
    };
    let passed = run_error.is_none() && composite_score >= 0.5;
    let tool_errors = collect_structured_tool_errors(&trace_records);
    let expected_atif_path = options.output_dir.as_ref().map(|out_dir| {
        out_dir
            .join(sanitize_path_segment(&case.name))
            .join(format!("attempt_{attempt}"))
            .join("agent")
            .join("trajectory.json")
            .to_string_lossy()
            .into_owned()
    });

    let mut report = EvalTrialReport {
        case_name: case.name.clone(),
        attempt,
        final_state,
        final_states,
        status,
        score: composite_score,
        passed,
        duration_ms,
        cost_usd: usage.totals.metered_cost_usd,
        prompt_tokens: usage.totals.tokens.input_tokens,
        completion_tokens: usage.totals.tokens.output_tokens,
        cached_tokens: usage.totals.tokens.cache_read_tokens.unwrap_or(0),
        rewards: rewards.clone(),
        graders: grader_outcomes,
        error: run_error,
        skipped_budget: false,
        service_error_counts,
        service_error_samples,
        tool_errors,
        atif_path: expected_atif_path,
    };

    if let Some(out_dir) = &options.output_dir
        && write_trial_artifacts(
            out_dir,
            &report,
            &atif,
            &trace_records,
            &rewards,
            &feedback_map,
        )
        .is_err()
    {
        report.atif_path = None;
    }

    report
}

async fn wait_until_quiescent_or_done(
    actor: &StarnessActor,
    chart: &CompiledChart,
    timeout: Duration,
) -> Result<(), ()> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut rx = actor.subscribe();
    loop {
        if actor.is_done() || !active_states_have_autonomous_work(&chart.ir, &actor.active_states())
        {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(());
        }
        match tokio::time::timeout(deadline - now, rx.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => return Ok(()),
            Err(_) => return Err(()),
        }
    }
}

async fn evaluate_grader(
    grader: &EvalGraderSpec,
    callbacks: &[OwnedFrozenValue],
    run_view: &Value,
    trace_hub: &Arc<crate::TraceHub>,
    ordinal: usize,
) -> GraderOutcome {
    match grader {
        EvalGraderSpec::FinalState {
            name,
            target,
            weight,
        } => {
            let actual = run_view
                .get("final_state")
                .and_then(Value::as_str)
                .unwrap_or("");
            let expected = target
                .as_ref()
                .map(|s| s.as_str().to_owned())
                .or_else(|| {
                    run_view
                        .get("expected")
                        .and_then(|e| e.get("state"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                });
            match expected {
                Some(exp) => {
                    let ok = actual == exp;
                    GraderOutcome {
                        name: name.clone(),
                        score: if ok { 1.0 } else { 0.0 },
                        weight: *weight,
                        feedback: if ok {
                            String::new()
                        } else {
                            format!("expected final_state `{exp}`, got `{actual}`")
                        },
                        error: None,
                    }
                }
                None => GraderOutcome {
                    name: name.clone(),
                    score: 0.0,
                    weight: *weight,
                    feedback: String::new(),
                    error: Some(
                        "grade_final_state has no `target` and case `expected.state` is missing"
                            .to_owned(),
                    ),
                },
            }
        }
        EvalGraderSpec::Fn {
            name,
            callback_idx,
            weight,
        } => {
            let Some(cb) = callbacks.get(*callback_idx) else {
                return GraderOutcome {
                    name: name.clone(),
                    score: 0.0,
                    weight: *weight,
                    feedback: String::new(),
                    error: Some("internal error: missing grader callback".to_owned()),
                };
            };
            match invoke_starlark_grader(cb, run_view) {
                Ok((score, feedback)) => GraderOutcome {
                    name: name.clone(),
                    score: score.clamp(0.0, 1.0),
                    weight: *weight,
                    feedback,
                    error: None,
                },
                Err(e) => GraderOutcome {
                    name: name.clone(),
                    score: 0.0,
                    weight: *weight,
                    feedback: String::new(),
                    error: Some(e.to_string()),
                },
            }
        }
        EvalGraderSpec::Decide {
            name,
            question,
            provider,
            evidence_callback_idx,
            threshold,
            weight,
        } => {
            let evidence = match evidence_callback_idx {
                Some(idx) => match callbacks
                    .get(*idx)
                    .ok_or_else(|| anyhow::anyhow!("missing evidence callback"))
                    .and_then(|cb| invoke_starlark_json(cb, run_view))
                {
                    Ok(v) => v,
                    Err(e) => {
                        return GraderOutcome {
                            name: name.clone(),
                            score: 0.0,
                            weight: *weight,
                            feedback: String::new(),
                            error: Some(format!("evidence builder failed: {e}")),
                        };
                    }
                },
                None => json!({
                    "context": run_view.get("context").cloned().unwrap_or(Value::Null),
                    "output": run_view.get("output").cloned().unwrap_or(Value::Null),
                }),
            };
            let input = build_decide_grader_input(provider, evidence, question, *threshold);
            let grader_exec = ExecCtx::new(
                Some(Arc::clone(trace_hub)),
                Some(InvokeMeta {
                    invoke_id: format!("grader_decide_{ordinal}_{name}"),
                    state: format!("grader:{name}"),
                    src: BuiltinService::Decide.service_name().to_owned(),
                    ordinal,
                    branch_name: None,
                }),
            );
            match crate::builtins::decide::execute_decision(
                &grader_exec,
                Value::Null,
                input,
            )
            .await {
                Ok(out) => score_decide_grader_output(name, *weight, &out),
                Err(e) => GraderOutcome {
                    name: name.clone(),
                    score: 0.0,
                    weight: *weight,
                    feedback: String::new(),
                    error: Some(format!("grade_decide failed: {e}")),
                },
            }
        }
        EvalGraderSpec::Llm {
            name,
            model,
            system,
            prompt_callback_idx,
            prompt_template,
            weight,
        } => {
            let prompt = if let Some(idx) = prompt_callback_idx {
                match callbacks
                    .get(*idx)
                    .ok_or_else(|| anyhow::anyhow!("missing prompt callback"))
                    .and_then(|cb| invoke_starlark_string(cb, run_view))
                {
                    Ok(s) => s,
                    Err(e) => {
                        return GraderOutcome {
                            name: name.clone(),
                            score: 0.0,
                            weight: *weight,
                            feedback: String::new(),
                            error: Some(format!("prompt builder failed: {e}")),
                        };
                    }
                }
            } else {
                prompt_template.clone().unwrap_or_default()
            };

            let judge_schema = json!({
                "name": "EvalJudgeScore",
                "schema": {
                    "type": "object",
                    "properties": {
                        "score": { "type": "number", "description": "Score between 0.0 and 1.0" },
                        "feedback": { "type": "string", "description": "Concise diagnostic feedback" }
                    },
                    "required": ["score", "feedback"],
                    "additionalProperties": false
                }
            });
            let mut input = Map::new();
            input.insert("model".to_owned(), json!(model));
            input.insert("prompt".to_owned(), json!(prompt));
            input.insert("schema".to_owned(), judge_schema);
            if let Some(sys) = system {
                input.insert("system".to_owned(), json!(sys));
            }
            let grader_exec = ExecCtx::new(
                Some(Arc::clone(trace_hub)),
                Some(InvokeMeta {
                    invoke_id: format!("grader_llm_{ordinal}_{name}"),
                    state: format!("grader:{name}"),
                    src: BuiltinService::Llm.service_name().to_owned(),
                    ordinal,
                    branch_name: None,
                }),
            );
            match crate::builtins::llm::execute_llm(
                &grader_exec,
                Value::Null,
                Value::Object(input),
            )
            .await {
                Ok(out) => {
                    let structured = out.get("structured").unwrap_or(&Value::Null);
                    let score = structured
                        .get("score")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                    let feedback = structured
                        .get("feedback")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    GraderOutcome {
                        name: name.clone(),
                        score,
                        weight: *weight,
                        feedback,
                        error: None,
                    }
                }
                Err(e) => GraderOutcome {
                    name: name.clone(),
                    score: 0.0,
                    weight: *weight,
                    feedback: String::new(),
                    error: Some(format!("grade_llm failed: {e}")),
                },
            }
        }
    }
}

fn build_decide_grader_input(
    provider: &Value,
    evidence: Value,
    question: &str,
    threshold: f64,
) -> Value {
    let provider_val = if provider.is_null() {
        json!({"provider": "typesafe", "model": "jev-1.14.0"})
    } else {
        provider.clone()
    };
    json!({
        "provider": provider_val,
        "evidence": evidence,
        "questions": {
            "grade": {
                "kind": "noul",
                "instructions": question,
                "threshold": threshold,
            }
        }
    })
}

fn score_decide_grader_output(name: &str, weight: f64, out: &Value) -> GraderOutcome {
    let Some(ans) = out.get("answers").and_then(|a| a.get("grade")) else {
        return GraderOutcome {
            name: name.to_owned(),
            score: 0.0,
            weight,
            feedback: String::new(),
            error: Some("grade_decide response missing `answers.grade`".to_owned()),
        };
    };
    if ans.get("refused").and_then(Value::as_bool) == Some(true) {
        return GraderOutcome {
            name: name.to_owned(),
            score: 0.0,
            weight,
            feedback: String::new(),
            error: Some("grade_decide question was refused".to_owned()),
        };
    }
    let score = match ans.get("probability").and_then(Value::as_f64) {
        Some(p) => p.clamp(0.0, 1.0),
        None => match ans.get("value").and_then(Value::as_bool) {
            Some(true) => 1.0,
            _ => 0.0,
        },
    };
    let feedback = ans
        .get("rationale")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    GraderOutcome {
        name: name.to_owned(),
        score,
        weight,
        feedback,
        error: None,
    }
}

fn invoke_starlark_grader(cb: &OwnedFrozenValue, run_view: &Value) -> anyhow::Result<(f64, String)> {
    let val = invoke_starlark_json(cb, run_view)?;
    if let Some(b) = val.as_bool() {
        return Ok((if b { 1.0 } else { 0.0 }, String::new()));
    }
    if let Some(f) = val.as_f64() {
        return Ok((f, String::new()));
    }
    if let Some(obj) = val.as_object() {
        let score = obj
            .get("score")
            .and_then(|s| s.as_f64().or_else(|| s.as_bool().map(|b| if b { 1.0 } else { 0.0 })))
            .ok_or_else(|| anyhow::anyhow!("grade_fn dict result must contain numeric `score`"))?;
        let feedback = obj
            .get("feedback")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return Ok((score, feedback));
    }
    bail!("grade_fn must return bool, float, or grade_result(score, feedback), got {val}")
}

fn invoke_starlark_string(cb: &OwnedFrozenValue, run_view: &Value) -> anyhow::Result<String> {
    let val = invoke_starlark_json(cb, run_view)?;
    val.as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow::anyhow!("expected string from Starlark callback, got {val}"))
}

fn invoke_starlark_json(cb: &OwnedFrozenValue, run_view: &Value) -> anyhow::Result<Value> {
    Module::with_temp_heap(|module| {
        // SAFETY: `module.frozen_heap()` retains a reference to `cb.owner()` for the lifetime of `module`.
        let callable_val = unsafe { cb.owned_frozen_value(module.frozen_heap()) }.to_value();
        let mut eval = Evaluator::new(&module);
        let arg: StarlarkVal<'_> = alloc_plain_json(run_view, eval.heap());
        let ret = eval
            .eval_function(callable_val, &[arg], &[])
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        ret.to_json_value()
            .map_err(|e| anyhow::anyhow!("failed to serialize Starlark callback return: {e}"))
    })
}

fn merge_context(base: &Value, case_ctx: &Value, cli_override: Option<&Value>) -> Value {
    let mut merged = match base {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    if let Value::Object(m) = case_ctx {
        for (k, v) in m {
            merged.insert(k.clone(), v.clone());
        }
    }
    if let Some(Value::Object(m)) = cli_override {
        for (k, v) in m {
            merged.insert(k.clone(), v.clone());
        }
    }
    Value::Object(merged)
}

fn aggregate_suite_report(
    suite_name: String,
    machine_id: String,
    cases: &[EvalCase],
    trials_per_case: u32,
    trials: Vec<EvalTrialReport>,
    output_dir: Option<&Path>,
) -> EvalSuiteReport {
    let total_trials = trials.len();
    let skipped_budget_trials = trials.iter().filter(|t| t.skipped_budget).count();
    let completed: Vec<&EvalTrialReport> = trials.iter().filter(|t| !t.skipped_budget).collect();
    let completed_trials = completed.len();

    let total_cost_usd: f64 = completed.iter().map(|t| t.cost_usd).sum();
    let total_prompt_tokens: u64 = completed.iter().map(|t| t.prompt_tokens).sum();
    let total_completion_tokens: u64 = completed.iter().map(|t| t.completion_tokens).sum();

    let mean_score = if completed_trials > 0 {
        completed.iter().map(|t| t.score).sum::<f64>() / completed_trials as f64
    } else {
        0.0
    };
    let pass_rate = if completed_trials > 0 {
        completed.iter().filter(|t| t.passed).count() as f64 / completed_trials as f64
    } else {
        0.0
    };
    let mean_cost_usd = if completed_trials > 0 {
        total_cost_usd / completed_trials as f64
    } else {
        0.0
    };
    let mean_duration_ms = if completed_trials > 0 {
        completed.iter().map(|t| t.duration_ms).sum::<u64>() / completed_trials as u64
    } else {
        0
    };

    let mut grader_sums: BTreeMap<String, (f64, usize)> = BTreeMap::new();
    for t in &completed {
        for (k, v) in &t.rewards {
            let entry = grader_sums.entry(k.clone()).or_insert((0.0, 0));
            entry.0 += *v;
            entry.1 += 1;
        }
    }
    let grader_means = grader_sums
        .into_iter()
        .map(|(k, (sum, cnt))| (k, if cnt > 0 { sum / cnt as f64 } else { 0.0 }))
        .collect();

    let mut case_summaries = Vec::with_capacity(cases.len());
    for c in cases {
        let c_trials: Vec<&EvalTrialReport> = completed
            .iter()
            .copied()
            .filter(|t| t.case_name == c.name)
            .collect();
        let n = c_trials.len();
        let c_mean_score = if n > 0 {
            c_trials.iter().map(|t| t.score).sum::<f64>() / n as f64
        } else {
            0.0
        };
        let c_pass_rate = if n > 0 {
            c_trials.iter().filter(|t| t.passed).count() as f64 / n as f64
        } else {
            0.0
        };
        let c_pass_at_k = c_trials.iter().any(|t| t.passed);
        let c_mean_cost = if n > 0 {
            c_trials.iter().map(|t| t.cost_usd).sum::<f64>() / n as f64
        } else {
            0.0
        };
        let c_mean_dur = if n > 0 {
            c_trials.iter().map(|t| t.duration_ms).sum::<u64>() / n as u64
        } else {
            0
        };
        let mut cg_sums: BTreeMap<String, (f64, usize)> = BTreeMap::new();
        for t in &c_trials {
            for (k, v) in &t.rewards {
                let e = cg_sums.entry(k.clone()).or_insert((0.0, 0));
                e.0 += *v;
                e.1 += 1;
            }
        }
        let c_grader_means = cg_sums
            .into_iter()
            .map(|(k, (sum, cnt))| (k, if cnt > 0 { sum / cnt as f64 } else { 0.0 }))
            .collect();

        case_summaries.push(EvalCaseSummary {
            case_name: c.name.clone(),
            attempts: n as u32,
            mean_score: c_mean_score,
            pass_rate: c_pass_rate,
            pass_at_k: c_pass_at_k,
            mean_cost_usd: c_mean_cost,
            mean_duration_ms: c_mean_dur,
            grader_means: c_grader_means,
        });
    }

    let mut service_error_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut service_error_samples: BTreeMap<String, String> = BTreeMap::new();
    for t in &completed {
        for (src, cnt) in &t.service_error_counts {
            *service_error_counts.entry(src.clone()).or_insert(0) += *cnt;
        }
        for (src, sample) in &t.service_error_samples {
            service_error_samples
                .entry(src.clone())
                .or_insert_with(|| sample.clone());
        }
    }

    EvalSuiteReport {
        schema_version: HEADLESS_SCHEMA_VERSION,
        suite_name,
        machine_id,
        total_cases: cases.len(),
        trials_per_case,
        total_trials,
        completed_trials,
        skipped_budget_trials,
        mean_score,
        pass_rate,
        total_cost_usd,
        mean_cost_usd,
        total_prompt_tokens,
        total_completion_tokens,
        mean_duration_ms,
        grader_means,
        cases: case_summaries,
        trials,
        service_error_counts,
        service_error_samples,
        output_dir: output_dir.map(|p| p.to_string_lossy().into_owned()),
    }
}

fn collect_structured_tool_errors(records: &[crate::TraceRecord]) -> Vec<StructuredToolError> {
    let mut errors = Vec::new();
    for rec in records {
        if let TraceEvent::ServiceFinished {
            invoke_id,
            src,
            ok,
            output,
            error,
            ..
        } = &rec.event
        {
            let call_id = (!invoke_id.is_empty()).then(|| invoke_id.clone());
            if !ok {
                let message = error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("service invocation failed")
                    .to_owned();
                errors.push(StructuredToolError {
                    tool: src.clone(),
                    message,
                    call_id,
                });
            } else if let Some(out) = output
                && out.get("is_error").and_then(Value::as_bool) == Some(true)
            {
                let message = out
                    .get("text")
                    .or_else(|| out.get("error"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool returned is_error=true")
                    .to_owned();
                errors.push(StructuredToolError {
                    tool: src.clone(),
                    message,
                    call_id,
                });
            }
        }
    }
    errors
}

/// Normalizes an arbitrary case name into a single safe directory component contained within
/// `output_dir`.
///
/// Guarantees the returned segment is non-empty, contains only ASCII alphanumeric characters,
/// `-`, `_`, or interior `.`, never starts or ends with `.`, and always parses as a single
/// `std::path::Component::Normal`.
fn sanitize_path_segment(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches('.');
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '_') {
        "_case".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Writes per-trial artifacts with `agent/trajectory.json` and verifier files written *before*
/// `result.json`, so a partial write failure never leaves `result.json` pointing at a missing
/// `atif_path`.
fn write_trial_artifacts(
    out_dir: &Path,
    report: &EvalTrialReport,
    atif: &AtifTrajectory,
    trace_records: &[crate::TraceRecord],
    rewards: &BTreeMap<String, f64>,
    feedback: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let trial_dir = out_dir
        .join(sanitize_path_segment(&report.case_name))
        .join(format!("attempt_{}", report.attempt));
    let agent_dir = trial_dir.join("agent");
    let verifier_dir = trial_dir.join("verifier");
    std::fs::create_dir_all(&agent_dir)?;
    std::fs::create_dir_all(&verifier_dir)?;

    std::fs::write(
        agent_dir.join("trajectory.json"),
        serde_json::to_string_pretty(atif)?,
    )?;
    let trace_lines: String = trace_records
        .iter()
        .map(|r| format!("{}\n", r.to_json_line()))
        .collect();
    std::fs::write(agent_dir.join("trace.jsonl"), trace_lines)?;
    std::fs::write(
        verifier_dir.join("reward.json"),
        serde_json::to_string_pretty(rewards)?,
    )?;
    std::fs::write(
        verifier_dir.join("feedback.json"),
        serde_json::to_string_pretty(feedback)?,
    )?;
    std::fs::write(
        trial_dir.join("result.json"),
        serde_json::to_string_pretty(report)?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use starness_starlark::compile_eval_suite_str;

    use super::*;

    #[tokio::test]
    async fn eval_suite_shared_parent_tracker_enforces_suite_budget_across_concurrent_trials() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use starness_ir::{CostSource, ResolvedBilling, TokenUsage};

        let src = r#"
load("@starness/eval", "eval_case", "eval_suite", "grade_final_state")

S = state_space("work", "done", "failed")

chart = statechart(
    id = "suite_budget_demo",
    initial = S.work,
    states = {
        S.work: state(
            invoke = invoke(src = "bill", on_done = S.done, on_error = S.failed),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)

evals = eval_suite(
    machine = chart,
    trials = 1,
    concurrency = 2,
    max_cost_usd = 0.05,
    dataset = [
        eval_case(name = "c1", expected = {"state": "done"}),
        eval_case(name = "c2", expected = {"state": "done"}),
        eval_case(name = "c3", expected = {"state": "done"}),
        eval_case(name = "c4", expected = {"state": "done"}),
        eval_case(name = "c5", expected = {"state": "done"}),
        eval_case(name = "c6", expected = {"state": "done"}),
    ],
    graders = [grade_final_state()],
)
"#;
        let compiled = compile_eval_suite_str("suite_budget.star", src, None)
            .expect("eval suite compiles");

        let invoke_calls = Arc::new(AtomicUsize::new(0));
        let budget_errors = Arc::new(AtomicUsize::new(0));
        let calls_for_factory = Arc::clone(&invoke_calls);
        let errs_for_factory = Arc::clone(&budget_errors);

        let report = run_eval_suite(
            &compiled,
            &EvalRunOptions {
                callbacks_factory: Some(Arc::new(move || {
                    let calls = Arc::clone(&calls_for_factory);
                    let errs = Arc::clone(&errs_for_factory);
                    HostCallbacks::default().on_async_service(
                        "bill",
                        move |exec, _ctx, _inp| {
                            let calls = Arc::clone(&calls);
                            let errs = Arc::clone(&errs);
                            async move {
                                // Yield briefly so both concurrent workers overlap before hitting the cap.
                                tokio::time::sleep(Duration::from_millis(15)).await;
                                if let Err(e) = exec.check_budget_before_invoke() {
                                    errs.fetch_add(1, Ordering::SeqCst);
                                    return Err(e);
                                }
                                calls.fetch_add(1, Ordering::SeqCst);
                                if let Err(e) = exec.report_usage(crate::UsageSample {
                                    provider: "openai".into(),
                                    model: "gpt-5".into(),
                                    billing: ResolvedBilling::Api,
                                    tokens: TokenUsage {
                                        input_tokens: 10,
                                        output_tokens: 5,
                                        total_tokens: 15,
                                        ..TokenUsage::default()
                                    },
                                    metered_cost_usd: Some(0.03),
                                    equivalent_cost_usd: None,
                                    cost_source: CostSource::ProviderReported,
                                }) {
                                    errs.fetch_add(1, Ordering::SeqCst);
                                    return Err(e);
                                }
                                Ok(json!({"ok": true}))
                            }
                        },
                    )
                })),
                ..Default::default()
            },
        )
        .await
        .expect("eval suite should finish cleanly");

        let total_calls = invoke_calls.load(Ordering::SeqCst);
        let total_budget_errs = budget_errors.load(Ordering::SeqCst);

        assert_eq!(report.total_trials, 6);
        assert!(
            total_calls < 6,
            "suite budget should halt trials early instead of invoking all 6; got {total_calls}"
        );
        assert!(
            report.skipped_budget_trials >= 1,
            "expected remaining trials to be skipped after suite cap; report={report:#?}"
        );
        assert!(
            total_budget_errs >= 1,
            "expected at least one trial to observe budget exceeded from shared parent tracker; errs={total_budget_errs}, calls={total_calls}"
        );
        assert!(
            report
                .trials
                .iter()
                .any(|t| t.skipped_budget && t.status == "skipped_budget"),
            "expected skipped_budget trial entries"
        );
        assert!(
            report
                .trials
                .iter()
                .any(|t| !t.skipped_budget && t.final_state == "failed"),
            "expected the trial that tripped the cap to fail via on_error; trials={:#?}",
            report.trials
        );
    }

    #[tokio::test]
    async fn runs_inline_eval_suite_and_writes_harbor_compatible_artifacts() {
        let src = r#"
load("@starness/eval", "eval_case", "eval_suite", "grade_final_state", "grade_fn", "grade_result", "send_event")

Ctx = record(prompt = field(str, ""), reply = field(str, ""))
S = state_space("waiting", "done", "rejected")

def save_reply(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, reply = "ack:" + str(ev.get("text", "")))

chart: StateChart = statechart(
    id = "echo_eval_demo",
    initial = S.waiting,
    context = Ctx(),
    states = {
        S.waiting: state(
            on = [
                transition(event = "ACCEPT", target = S.done, assign = save_reply),
                transition(event = "REJECT", target = S.rejected),
            ],
        ),
        S.done: final_state(output = {"ok": True}),
        S.rejected: final_state(output = {"ok": False}),
    },
)

evals = eval_suite(
    machine = chart,
    trials = 1,
    concurrency = 2,
    dataset = [
        eval_case(
            name = "accept_case",
            events = [send_event("ACCEPT", {"text": "hello"})],
            expected = {"state": "done", "reply": "ack:hello"},
        ),
        eval_case(
            name = "reject_case",
            events = [send_event("REJECT")],
            expected = {"state": "rejected"},
        ),
    ],
    graders = [
        grade_final_state(),
        grade_fn(
            "reply_match",
            lambda run: grade_result(
                score = 1.0 if (not run["expected"].get("reply") or run["context"]["reply"] == run["expected"]["reply"]) else 0.0,
                feedback = "reply=" + str(run["context"]["reply"]),
            ),
        ),
    ],
)
"#;

        let compiled = compile_eval_suite_str("echo_eval.star", src, None)
            .expect("eval suite should compile");

        let tmp = std::env::temp_dir().join(format!(
            "starness_eval_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);

        let report = run_eval_suite(
            &compiled,
            &EvalRunOptions {
                output_dir: Some(tmp.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("eval suite should execute");

        assert_eq!(report.total_cases, 2);
        assert_eq!(report.completed_trials, 2);
        assert!((report.mean_score - 1.0).abs() < 1e-9);
        assert!((report.pass_rate - 1.0).abs() < 1e-9);

        assert!(tmp.join("summary.json").is_file());
        assert!(tmp.join("accept_case/attempt_1/agent/trajectory.json").is_file());
        assert!(tmp.join("accept_case/attempt_1/verifier/reward.json").is_file());

        assert!(report.service_error_counts.is_empty());
        assert!(report.service_error_samples.is_empty());
        let summary_raw = std::fs::read_to_string(tmp.join("summary.json")).unwrap();
        assert!(!summary_raw.contains("service_error_counts"));

        let cmp = compare_eval_reports(&report, &report);
        assert!(cmp.mean_score_delta.abs() < 1e-9);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn eval_suite_surfaces_service_error_counts_on_silent_on_error_fallback() {
        let src = r#"
load("@starness/eval", "eval_case", "eval_suite", "grade_final_state")

S = state_space("calling", "fallback")

chart = machine(
    id = "silent_fallback",
    initial = S.calling,
    states = {
        S.calling: state(
            invoke = invoke(
                src = "flaky_decide",
                on_done = S.fallback,
                on_error = S.fallback,
            ),
        ),
        S.fallback: final_state(),
    },
)

suite = eval_suite(
    name = "silent_fallback_eval",
    machine = chart,
    dataset = [
        eval_case(name = "c1", expected = {"state": "fallback"}),
        eval_case(name = "c2", expected = {"state": "fallback"}),
    ],
    graders = [grade_final_state()],
)
"#;
        let compiled = compile_eval_suite_str("fallback_eval.star", src, None)
            .expect("eval suite should compile");

        let tmp = std::env::temp_dir().join(format!(
            "starness_eval_svc_err_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);

        let report = run_eval_suite(
            &compiled,
            &EvalRunOptions {
                output_dir: Some(tmp.clone()),
                callbacks_factory: Some(Arc::new(|| {
                    HostCallbacks::new().on_async_service(
                        "flaky_decide",
                        |_exec, _ctx, _input| async {
                        Err(anyhow::anyhow!("HTTP 404 Not Found"))
                    })
                })),
                ..Default::default()
            },
        )
        .await
        .expect("eval suite should complete");

        // Both trials hit fallback and technically passed the final_state grader,
        // yet `service_error_counts` surfaces the silent service failures.
        assert_eq!(report.completed_trials, 2);
        assert_eq!(report.service_error_counts.get("flaky_decide"), Some(&2));
        assert!(
            report
                .service_error_samples
                .get("flaky_decide")
                .is_some_and(|s| s.contains("HTTP 404"))
        );

        let summary_raw = std::fs::read_to_string(tmp.join("summary.json")).unwrap();
        let summary_val: Value = serde_json::from_str(&summary_raw).unwrap();
        assert_eq!(summary_val["service_error_counts"]["flaky_decide"], json!(2));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn decide_grader_input_matches_decide_driver_schema() {
        let default_input =
            build_decide_grader_input(&Value::Null, json!({"output": "ok"}), "Is it valid?", 0.6);
        assert_eq!(default_input["provider"]["provider"], "typesafe");
        assert_eq!(default_input["provider"]["model"], "jev-1.14.0");
        assert!(default_input["provider"].get("kind").is_none());

        let questions = default_input["questions"]
            .as_object()
            .expect("questions must be an object");
        let (built, metas) = crate::builtins::decide::build_questions_schema(questions)
            .expect("decide grader question schema must parse cleanly");
        assert_eq!(built.len(), 1);
        assert_eq!(metas["grade"].kind, "noul");
        assert!((metas["grade"].threshold - 0.6).abs() < f64::EPSILON);

        let custom_provider = json!({"provider": "openai", "model": "gpt-6-luna"});
        let custom_input =
            build_decide_grader_input(&custom_provider, json!({"ctx": 1}), "Good?", 0.5);
        assert_eq!(custom_input["provider"], custom_provider);
    }

    #[test]
    fn decide_grader_scores_calibrated_yes_probability_and_handles_refusal() {
        let yes_out = json!({
            "answers": {
                "grade": {
                    "kind": "noul",
                    "refused": false,
                    "value": true,
                    "threshold": 0.5,
                    "probability": 0.87
                }
            }
        });
        let yes = score_decide_grader_output("quality", 2.0, &yes_out);
        assert!(yes.error.is_none());
        assert!((yes.score - 0.87).abs() < f64::EPSILON);
        assert!((yes.weight - 2.0).abs() < f64::EPSILON);

        let no_out = json!({
            "answers": {
                "grade": {
                    "kind": "noul",
                    "refused": false,
                    "value": false,
                    "threshold": 0.5,
                    "probability": 0.12
                }
            }
        });
        let no = score_decide_grader_output("quality", 1.0, &no_out);
        assert!(no.error.is_none());
        assert!((no.score - 0.12).abs() < f64::EPSILON);

        let fallback_bool = json!({
            "answers": {
                "grade": {
                    "kind": "noul",
                    "refused": false,
                    "value": true
                }
            }
        });
        assert!((score_decide_grader_output("q", 1.0, &fallback_bool).score - 1.0).abs() < f64::EPSILON);

        let refused = json!({
            "answers": {
                "grade": {
                    "kind": "noul",
                    "refused": true,
                    "value": Value::Null,
                    "probability": Value::Null
                }
            }
        });
        let ref_out = score_decide_grader_output("quality", 1.0, &refused);
        assert_eq!(ref_out.score, 0.0);
        assert!(ref_out.error.is_some());

        let missing = score_decide_grader_output("quality", 1.0, &json!({"answers": {}}));
        assert_eq!(missing.score, 0.0);
        assert!(missing.error.is_some());
    }

    #[test]
    fn load_harbor_cases_uses_typed_harbor_meta_not_expected() {
        let dir = std::env::temp_dir().join(format!(
            "starness_harbor_meta_test_{}",
            std::process::id()
        ));
        let task_dir = dir.join("task_alpha");
        std::fs::create_dir_all(task_dir.join("tests")).unwrap();
        std::fs::write(task_dir.join("instruction.md"), "fix the bug").unwrap();
        std::fs::write(task_dir.join("tests/test.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(
            task_dir.join("task.toml"),
            "[task]\nname = \"alpha\"\n[metadata]\ntags = [\"smoke\"]\n",
        )
        .unwrap();

        let cases = load_harbor_cases(&dir, "prompt", None, "text").expect("load harbor");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(cases.len(), 1);
        let c = &cases[0];
        assert_eq!(c.name, "alpha");
        assert!(c.expected.get("harbor_task_dir").is_none());
        assert!(c.expected.get("harbor_verifier").is_none());
        let harbor = c.harbor.as_ref().expect("harbor meta should be populated");
        assert_eq!(harbor.task_dir, task_dir);
        assert_eq!(harbor.verifier, Some(task_dir.join("tests/test.sh")));
    }

    #[test]
    fn load_jsonl_cases_preserves_reserved_keys_inside_input_and_context() {
        let path = std::env::temp_dir().join(format!(
            "starness_jsonl_reserved_test_{}.jsonl",
            std::process::id()
        ));
        let content = [
            r#"{"id":"row_1","name":"explicit_input","tags":["a"],"input":{"id":"in-1","name":"kept","tags":["inner"]}}"#,
            r#"{"id":"row_2","name":"explicit_context","tags":["b"],"context":{"id":"c-1","name":"ctx-kept","tags":["ctx-inner"]}}"#,
            r#"{"id":"row_3","name":"legacy_top","tags":["c"],"prompt":"hello"}"#,
        ]
        .join("\n");
        std::fs::write(&path, content).unwrap();

        let cases = load_jsonl_cases(&path, None).expect("load jsonl");
        let _ = std::fs::remove_file(&path);

        assert_eq!(cases.len(), 3);
        assert_eq!(
            cases[0].context,
            json!({"id": "in-1", "name": "kept", "tags": ["inner"]})
        );
        assert_eq!(
            cases[1].context,
            json!({"id": "c-1", "name": "ctx-kept", "tags": ["ctx-inner"]})
        );
        assert_eq!(cases[2].context, json!({"prompt": "hello"}));
    }

    #[test]
    fn grader_exec_usage_rolls_up_into_trial_and_parent_suite_tracker_tripping_cap() {
        let suite_usage = Arc::new(UsageTracker::new(Some(BudgetDef {
            max_cost_usd: Some(0.05),
            ..Default::default()
        })));
        let trial_hub = crate::trace::TraceHub::with_options(
            "trial_rollup",
            None,
            0,
            std::collections::HashMap::new(),
            100,
            None,
            Some(Arc::clone(&suite_usage)),
            None,
        );

        // Trial step spends $0.03 (under cap).
        let trial_exec = ExecCtx::new(
            Some(Arc::clone(&trial_hub)),
            Some(InvokeMeta {
                invoke_id: "inv_trial".to_owned(),
                state: "work".to_owned(),
                src: "llm".to_owned(),
                ordinal: 0,
                branch_name: None,
            }),
        );
        trial_exec
            .report_usage(crate::UsageSample {
                provider: "openai".into(),
                model: "gpt-5".into(),
                billing: starness_ir::ResolvedBilling::Api,
                tokens: starness_ir::TokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    total_tokens: 150,
                    ..Default::default()
                },
                metered_cost_usd: Some(0.03),
                equivalent_cost_usd: None,
                cost_source: starness_ir::CostSource::ProviderReported,
            })
            .expect("trial usage under cap");
        assert!(suite_usage.check_before_invoke().is_ok());

        // Grader ExecCtx shares trial_hub and spends $0.03 -> trips shared $0.05 suite cap.
        let grader_exec = ExecCtx::new(
            Some(Arc::clone(&trial_hub)),
            Some(InvokeMeta {
                invoke_id: "grader_llm_0_judge".to_owned(),
                state: "grader:judge".to_owned(),
                src: BuiltinService::Llm.service_name().to_owned(),
                ordinal: 0,
                branch_name: None,
            }),
        );
        let _ = grader_exec.report_usage(crate::UsageSample {
            provider: "openai".into(),
            model: "gpt-5".into(),
            billing: starness_ir::ResolvedBilling::Api,
            tokens: starness_ir::TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
                total_tokens: 150,
                ..Default::default()
            },
            metered_cost_usd: Some(0.03),
            equivalent_cost_usd: None,
            cost_source: starness_ir::CostSource::ProviderReported,
        });

        let trial_report = trial_hub.usage_tracker().report();
        let suite_report = suite_usage.report();
        assert_eq!(trial_report.totals.calls, 2);
        assert!((trial_report.totals.metered_cost_usd - 0.06).abs() < 1e-9);
        assert_eq!(suite_report.totals.calls, 2);
        assert!((suite_report.totals.metered_cost_usd - 0.06).abs() < 1e-9);
        assert!(
            suite_usage.check_before_invoke().is_err(),
            "grader spend must roll up and trip parent suite budget cap"
        );
    }

    #[tokio::test]
    async fn service_error_counts_remain_exact_when_failures_exceed_tiny_history_cap() {
        let hub = crate::trace::TraceHub::with_history_capacity(
            "tiny_cap_eval",
            std::collections::HashMap::new(),
            2,
        );
        for i in 0..8 {
            let exec = ExecCtx::new(
                Some(Arc::clone(&hub)),
                Some(InvokeMeta {
                    invoke_id: format!("inv_{i}"),
                    state: "call".to_owned(),
                    src: "flaky_svc".to_owned(),
                    ordinal: i,
                    branch_name: None,
                }),
            );
            exec.started(&json!({"attempt": i}));
            exec.finished(
                Err(format!("transient failure #{i}")),
                Instant::now(),
            );
        }
        assert_eq!(
            hub.history().len(),
            2,
            "history ring buffer must evict down to tiny history_cap"
        );
        assert_eq!(hub.service_error_counts().get("flaky_svc"), Some(&8));
        assert!(
            hub.service_error_samples()
                .get("flaky_svc")
                .is_some_and(|s| s.contains("transient failure"))
        );
    }

    #[tokio::test]
    async fn multi_trial_eval_report_populates_structured_fields_for_all_attempts() {
        let src = r#"
load("@starness/eval", "eval_case", "eval_suite", "grade_final_state")

S = state_space("calling", "fallback")

chart = statechart(
    id = "multi_trial_contract",
    initial = S.calling,
    states = {
        S.calling: state(
            invoke = invoke(
                src = "flaky_tool",
                on_done = S.fallback,
                on_error = S.fallback,
            ),
        ),
        S.fallback: final_state(),
    },
)

suite = eval_suite(
    name = "multi_trial_eval",
    machine = chart,
    trials = 2,
    concurrency = 2,
    dataset = [
        eval_case(name = "case_a", expected = {"state": "fallback"}),
    ],
    graders = [grade_final_state()],
)
"#;
        let compiled = compile_eval_suite_str("multi_trial.star", src, None)
            .expect("multi-trial eval suite should compile");

        let tmp = std::env::temp_dir().join(format!(
            "starness_eval_multi_trial_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);

        let report = run_eval_suite(
            &compiled,
            &EvalRunOptions {
                output_dir: Some(tmp.clone()),
                callbacks_factory: Some(Arc::new(|| {
                    HostCallbacks::new().on_async_service(
                        "flaky_tool",
                        |_exec, _ctx, _input| async {
                            Err(anyhow::anyhow!("rate limited 429"))
                        },
                    )
                })),
                ..Default::default()
            },
        )
        .await
        .expect("eval suite should finish");

        assert_eq!(report.schema_version, HEADLESS_SCHEMA_VERSION);
        assert_eq!(report.trials.len(), 2);

        for attempt in [1u32, 2u32] {
            let trial = report
                .trials
                .iter()
                .find(|t| t.attempt == attempt)
                .unwrap_or_else(|| panic!("missing attempt {attempt}"));
            assert_eq!(trial.final_states, vec!["fallback"]);
            assert!(trial.cost_usd >= 0.0);
            assert_eq!(trial.tool_errors.len(), 1);
            assert_eq!(trial.tool_errors[0].tool, "flaky_tool");
            assert!(trial.tool_errors[0].message.contains("rate limited 429"));
            assert!(trial.tool_errors[0].call_id.is_some());
            let atif_path = trial
                .atif_path
                .as_deref()
                .unwrap_or_else(|| panic!("attempt {attempt} missing atif_path"));
            assert!(
                atif_path.contains(&format!("attempt_{attempt}/agent/trajectory.json")),
                "unexpected atif_path: {atif_path}"
            );
            assert!(Path::new(atif_path).is_file(), "missing file at {atif_path}");
        }

        // Verify legacy summary JSON without new fields still deserializes cleanly.
        let mut val = serde_json::to_value(&report).unwrap();
        let obj = val.as_object_mut().unwrap();
        obj.remove("schema_version");
        for t in obj.get_mut("trials").unwrap().as_array_mut().unwrap() {
            let t_obj = t.as_object_mut().unwrap();
            t_obj.remove("tool_errors");
            t_obj.remove("atif_path");
        }
        let decoded: EvalSuiteReport =
            serde_json::from_value(val).expect("legacy EvalSuiteReport must deserialize");
        assert_eq!(decoded.schema_version, HEADLESS_SCHEMA_VERSION);
        assert!(decoded.trials.iter().all(|t| t.tool_errors.is_empty()));
        assert!(decoded.trials.iter().all(|t| t.atif_path.is_none()));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn eval_case_traversal_stays_contained_and_mcp_is_error_records_tool_error() {
        let src = r#"
load("@starness/eval", "eval_case", "eval_suite", "grade_final_state")
S = state_space("calling", "done")
chart = statechart(
    id = "eval_containment",
    initial = S.calling,
    states = {
        S.calling: state(
            invoke = invoke(src = "mcp_tool", on_done = S.done, on_error = S.done),
        ),
        S.done: final_state(),
    },
)
suite = eval_suite(
    name = "containment",
    machine = chart,
    trials = 1,
    dataset = [eval_case(name = "..", expected = {"state": "done"})],
    graders = [grade_final_state()],
)
"#;
        let compiled = compile_eval_suite_str("containment.star", src, None).unwrap();
        let parent = std::env::temp_dir().join(format!(
            "starness_eval_contain_{}",
            std::process::id()
        ));
        let out_dir = parent.join("out");
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&out_dir).unwrap();

        let report = run_eval_suite(
            &compiled,
            &EvalRunOptions {
                output_dir: Some(out_dir.clone()),
                callbacks_factory: Some(Arc::new(|| {
                    HostCallbacks::new().on_async_service(
                        "mcp_tool",
                        |_exec, _ctx, _input| async {
                            Ok(json!({ "is_error": true, "text": "boom from mcp" }))
                        },
                    )
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(!parent.join("attempt_1").exists(), "case name escaped out_dir");
        let trial = &report.trials[0];
        assert_eq!(trial.tool_errors.len(), 1);
        assert_eq!(trial.tool_errors[0].tool, "mcp_tool");
        assert!(trial.tool_errors[0].message.contains("boom from mcp"));
        let atif_path = Path::new(trial.atif_path.as_deref().unwrap());
        assert!(atif_path.starts_with(&out_dir));
        assert!(atif_path.is_file());

        // Partial write failure: block `agent` dir by placing a regular file there.
        let blocked_dir = parent.join("blocked");
        let trial_dir = blocked_dir.join("_case").join("attempt_1");
        std::fs::create_dir_all(&trial_dir).unwrap();
        std::fs::write(trial_dir.join("agent"), "not-a-dir").unwrap();
        let partial_report = run_eval_suite(
            &compiled,
            &EvalRunOptions {
                output_dir: Some(blocked_dir.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(partial_report.trials[0].atif_path.is_none());
        assert!(
            !trial_dir.join("result.json").exists(),
            "result.json must not be written when trajectory.json fails"
        );

        let _ = std::fs::remove_dir_all(&parent);
    }

    mod prop {
        use std::path::Component;
        use proptest::prelude::*;
        use super::*;

        proptest! {
            #[test]
            fn sanitize_path_segment_is_always_single_normal_component(raw in ".*") {
                let seg = sanitize_path_segment(&raw);
                prop_assert!(!seg.is_empty());
                prop_assert!(!seg.starts_with('.'));
                prop_assert!(!seg.ends_with('.'));
                prop_assert!(!seg.contains('/') && !seg.contains('\\'));
                let comps: Vec<Component<'_>> = Path::new(&seg).components().collect();
                prop_assert_eq!(comps.len(), 1);
                prop_assert!(matches!(comps[0], Component::Normal(_)));
            }

            #[test]
            fn eval_contracts_round_trip_under_arbitrary_precision(
                dur in any::<u64>(),
                prompt_tok in 0u64..1_000_000_000,
                cost in 0.0f64..1000.0f64,
                msg in "[ -~]{0,30}",
            ) {
                let tool_err = StructuredToolError {
                    tool: "mcp_tool".to_owned(),
                    message: msg.clone(),
                    call_id: Some("call_1".to_owned()),
                };
                let trial = EvalTrialReport {
                    case_name: "c1".to_owned(),
                    attempt: 1,
                    final_state: "done".to_owned(),
                    final_states: vec!["done".to_owned()],
                    status: "done".to_owned(),
                    score: 0.75,
                    passed: true,
                    duration_ms: dur,
                    cost_usd: cost,
                    prompt_tokens: prompt_tok,
                    completion_tokens: 5,
                    cached_tokens: 0,
                    rewards: BTreeMap::from([("r".to_owned(), 0.75)]),
                    graders: vec![GraderOutcome {
                        name: "r".to_owned(),
                        score: 0.75,
                        weight: 1.0,
                        feedback: msg,
                        error: None,
                    }],
                    error: None,
                    skipped_budget: false,
                    service_error_counts: BTreeMap::new(),
                    service_error_samples: BTreeMap::new(),
                    tool_errors: vec![tool_err.clone()],
                    atif_path: Some("out/c1/attempt_1/agent/trajectory.json".to_owned()),
                };
                let decoded_err: StructuredToolError =
                    serde_json::from_str(&serde_json::to_string(&tool_err).unwrap()).unwrap();
                prop_assert_eq!(decoded_err, tool_err);
                let decoded_trial: EvalTrialReport =
                    serde_json::from_str(&serde_json::to_string(&trial).unwrap()).unwrap();
                prop_assert_eq!(decoded_trial, trial);
            }
        }

        #[test]
        fn sanitize_path_segment_handles_known_traversal_inputs() {
            for bad in ["", ".", "..", "...", "../escape", ".hidden", "a/b\\c", "___"] {
                let seg = sanitize_path_segment(bad);
                let comps: Vec<Component<'_>> = Path::new(&seg).components().collect();
                assert_eq!(comps.len(), 1, "input {bad:?} -> {seg:?}");
                assert!(matches!(comps[0], Component::Normal(_)), "input {bad:?} -> {seg:?}");
                assert!(!seg.starts_with('.'), "input {bad:?} -> {seg:?}");
            }
        }
    }
}
