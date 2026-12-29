//! Versioned headless JSON contracts and programmatic API for external harnesses,
//! SDKs, and CI tooling (`check`, `run`, `llm`, and `eval`).
//!
//! All wire types in this module avoid `#[serde(flatten)]` and internally tagged enums
//! so deserialization remains safe with `serde_json/arbitrary_precision` enabled.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use starness_ir::{BudgetOverride, BuiltinService, CanonicalMessage, IrDiagnostic};
use starness_starlark::{
    ChartCompileError, CompiledArtifact, CompiledChart, compile_starlark_artifact_file,
    compile_starlark_artifact_file_with_source, infer_decision_provider,
};

use crate::engine::MachineStatus;
use crate::exec_ctx::{ExecCtx, InvokeMeta};
use crate::pricing::{DecisionModelCheck, LlmModelCheck, PricingService};
use crate::trace::{TraceEvent, TraceHub, TraceRecord};
use crate::usage::UsageReport;
use crate::{
    HostCallbacks, StarnessActor, StarnessSyncRunner, active_states_have_autonomous_work,
    eval_initial_context_for_input,
};

/// Current schema version for all headless JSON contracts (`check`, `run`, `llm`, `eval`).
pub const HEADLESS_SCHEMA_VERSION: u32 = 1;

/// Machine-readable compiler, typechecker, IR, or view-sheet diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredDiagnostic {
    /// `"error"` or `"warning"`.
    pub severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

impl StructuredDiagnostic {
    /// Creates an error diagnostic with optional code, location, and help text.
    pub fn error(
        code: Option<impl Into<String>>,
        message: impl Into<String>,
        file: Option<impl Into<String>>,
        line: Option<usize>,
        column: Option<usize>,
        help: Option<impl Into<String>>,
    ) -> Self {
        Self {
            severity: "error".to_owned(),
            code: code.map(Into::into),
            message: message.into(),
            file: file.map(Into::into),
            line,
            column,
            help: help.map(Into::into),
        }
    }

    /// Creates a warning diagnostic.
    pub fn warning(
        code: Option<impl Into<String>>,
        message: impl Into<String>,
        file: Option<impl Into<String>>,
    ) -> Self {
        Self {
            severity: "warning".to_owned(),
            code: code.map(Into::into),
            message: message.into(),
            file: file.map(Into::into),
            line: None,
            column: None,
            help: None,
        }
    }

    /// Converts a spanned [`IrDiagnostic`] into a [`StructuredDiagnostic`].
    pub fn from_ir_diagnostic(diag: &IrDiagnostic, fallback_file: Option<&str>) -> Self {
        let (file, line, column) = match &diag.span {
            Some(span) => (
                Some(span.file.clone()),
                Some(span.line as usize),
                Some(span.col as usize),
            ),
            None => (fallback_file.map(ToOwned::to_owned), None, None),
        };
        Self {
            severity: "error".to_owned(),
            code: Some(diag.code().to_owned()),
            message: diag.error.to_string(),
            file,
            line,
            column,
            help: diag.help.clone(),
        }
    }

    /// Converts a [`ChartCompileError`] into one or more spanned [`StructuredDiagnostic`]s
    /// using the structured AST, evaluator, and IR spans captured by `starness-starlark`.
    pub fn from_compile_error(fallback_file: &str, err: &ChartCompileError) -> Vec<Self> {
        err.structured_diagnostics(fallback_file)
            .into_iter()
            .map(|d| Self {
                severity: "error".to_owned(),
                code: Some(d.code.to_owned()),
                message: d.message,
                file: d.file,
                line: d.line,
                column: d.column,
                help: d.help,
            })
            .collect()
    }
}

/// Validates literal `@starness/decide` and `@starness/llm` model IDs (plus `Ctx` model defaults)
/// against the embedded offline `models.dev` catalog (`PricingService::global()`).
///
/// Emits `StructuredDiagnostic` entries with code `"model-error"` (incompatible known model) or
/// `"model-warning"` (deprecated or unknown model). Shared by `check_source`, `check_file`, and
/// `starness check` so programmatic callers and the CLI agree on `ok`.
pub fn validate_chart_models(file: &str, compiled: &CompiledChart) -> Vec<StructuredDiagnostic> {
    let svc = PricingService::global();
    let mut diagnostics = Vec::new();

    for site in &compiled.ast_scan.decision_model_sites {
        if site.has_custom_endpoint {
            continue;
        }
        match svc.check_decision_model(&site.provider, &site.model) {
            DecisionModelCheck::Supported => {}
            DecisionModelCheck::KnownNonDecision {
                detected_type,
                supported_examples,
            } => {
                let supported = if supported_examples.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; supported: [{}]",
                        supported_examples
                            .iter()
                            .map(|m| format!("'{m}'"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                diagnostics.push(StructuredDiagnostic::error(
                    Some("model-error"),
                    format!(
                        "`@starness/decide` provider `{}` does not support `{}` ({detected_type}){supported} (pass a custom `endpoint` to override, or run `starness models list --type decision`)",
                        site.provider, site.model
                    ),
                    Some(file),
                    None,
                    None,
                    None::<String>,
                ));
            }
            DecisionModelCheck::Unknown { supported_examples } => {
                let supported = if supported_examples.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; supported: [{}]",
                        supported_examples
                            .iter()
                            .map(|m| format!("'{m}'"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                diagnostics.push(StructuredDiagnostic::warning(
                    Some("model-warning"),
                    format!(
                        "`@starness/decide` model `{}` is not in the local models.dev catalog for `{}`{supported}; run `starness models list --type decision --refresh`",
                        site.model, site.provider
                    ),
                    Some(file),
                ));
            }
        }
    }

    if compiled.ast_scan.uses_ctx_decision_model
        && let Some(default_dm) = compiled
            .ir
            .context
            .get("decision_model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let inferred_prov = infer_decision_provider(default_dm);
        match svc.check_decision_model(inferred_prov, default_dm) {
            DecisionModelCheck::Supported => {}
            DecisionModelCheck::KnownNonDecision {
                detected_type,
                supported_examples,
            } => {
                let supported = if supported_examples.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; supported: [{}]",
                        supported_examples
                            .iter()
                            .map(|m| format!("'{m}'"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                diagnostics.push(StructuredDiagnostic::error(
                    Some("model-error"),
                    format!(
                        "{file}: Ctx default `decision_model = \"{default_dm}\"` ({detected_type}) is not supported by `{inferred_prov}` Decisions API{supported} (run `starness models list --type decision`)"
                    ),
                    Some(file),
                    None,
                    None,
                    None::<String>,
                ));
            }
            DecisionModelCheck::Unknown { .. } => {
                diagnostics.push(StructuredDiagnostic::warning(
                    Some("model-warning"),
                    format!(
                        "{file}: Ctx default `decision_model = \"{default_dm}\"` is not in the local models.dev catalog; run `starness models list --type decision --refresh`"
                    ),
                    Some(file),
                ));
            }
        }
    }

    for site in &compiled.ast_scan.llm_model_sites {
        if site.has_custom_endpoint {
            continue;
        }
        match svc.check_llm_model(&site.model) {
            LlmModelCheck::Supported { deprecated: false } => {}
            LlmModelCheck::Supported { deprecated: true } => {
                diagnostics.push(StructuredDiagnostic::warning(
                    Some("model-warning"),
                    format!(
                        "{file}: `@starness/llm` model `{}` is marked deprecated in models.dev (run `starness models list` for current models)",
                        site.model
                    ),
                    Some(file),
                ));
            }
            LlmModelCheck::KnownNonChat { detected_type } => {
                diagnostics.push(StructuredDiagnostic::error(
                    Some("model-error"),
                    format!(
                        "{file}: `@starness/llm` model `{}` is a `{detected_type}` model and cannot be used with `invoke_llm` (pass a custom `endpoint` to override, or run `starness models list`)",
                        site.model
                    ),
                    Some(file),
                    None,
                    None,
                    None::<String>,
                ));
            }
            LlmModelCheck::Unknown => {
                diagnostics.push(StructuredDiagnostic::warning(
                    Some("model-warning"),
                    format!(
                        "{file}: `@starness/llm` model `{}` is not in the local models.dev catalog (run `starness models list --refresh` or ignore if local/fine-tuned)",
                        site.model
                    ),
                    Some(file),
                ));
            }
        }
    }

    if compiled.ast_scan.uses_ctx_llm_model
        && let Some(default_m) = compiled
            .ir
            .context
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        match svc.check_llm_model(default_m) {
            LlmModelCheck::Supported { deprecated: false } => {}
            LlmModelCheck::Supported { deprecated: true } => {
                diagnostics.push(StructuredDiagnostic::warning(
                    Some("model-warning"),
                    format!(
                        "{file}: Ctx default `model = \"{default_m}\"` is marked deprecated in models.dev (run `starness models list`)"
                    ),
                    Some(file),
                ));
            }
            LlmModelCheck::KnownNonChat { detected_type } => {
                diagnostics.push(StructuredDiagnostic::error(
                    Some("model-error"),
                    format!(
                        "{file}: Ctx default `model = \"{default_m}\"` is a `{detected_type}` model and cannot be used with `invoke_llm` (run `starness models list`)"
                    ),
                    Some(file),
                    None,
                    None,
                    None::<String>,
                ));
            }
            LlmModelCheck::Unknown => {
                diagnostics.push(StructuredDiagnostic::warning(
                    Some("model-warning"),
                    format!(
                        "{file}: Ctx default `model = \"{default_m}\"` is not in the local models.dev catalog (run `starness models list --refresh`)"
                    ),
                    Some(file),
                ));
            }
        }
    }

    diagnostics
}

/// Structured result of checking one `.star` artifact (or external `.ui.json` sheet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFileReport {
    pub ok: bool,
    pub file: String,
    /// `"statechart"`, `"test_suite"`, `"eval_suite"`, `"ui_sheet"`, or `"unknown"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub diagnostics: Vec<StructuredDiagnostic>,
    pub duration_ms: u64,
}

/// Versioned aggregate result emitted by `starness check --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSuiteReport {
    pub schema_version: u32,
    pub ok: bool,
    pub files: Vec<CheckFileReport>,
    pub duration_ms: u64,
}

impl CheckSuiteReport {
    /// Builds a [`CheckSuiteReport`] from per-file results.
    pub fn from_files(files: Vec<CheckFileReport>, duration_ms: u64) -> Self {
        let ok = files.iter().all(|f| f.ok);
        Self {
            schema_version: HEADLESS_SCHEMA_VERSION,
            ok,
            files,
            duration_ms,
        }
    }
}

/// Checks an in-memory Starlark source buffer without requiring temporary files.
///
/// Relative `load(...)` statements resolve relative to `filename` when present on disk;
/// built-in `@starness/*` modules resolve purely in memory.
pub fn check_source(filename: &str, src: &str, export: Option<&str>) -> CheckFileReport {
    let started = Instant::now();
    match compile_starlark_artifact_file_with_source(filename, Some(src), export) {
        Ok(artifact) => artifact_to_check_report(filename, artifact, started.elapsed()),
        Err(err) => CheckFileReport {
            ok: false,
            file: filename.to_owned(),
            kind: "unknown".to_owned(),
            machine_id: None,
            diagnostics: StructuredDiagnostic::from_compile_error(filename, &err),
            duration_ms: duration_ms_u64(started.elapsed()),
        },
    }
}

/// Checks a `.star` file on disk (`StateChart`, `TestSuite`, or `EvalSuite`).
pub fn check_file(path: &Path, export: Option<&str>) -> CheckFileReport {
    let started = Instant::now();
    let display = path.display().to_string();
    match compile_starlark_artifact_file(path, export) {
        Ok(artifact) => artifact_to_check_report(&display, artifact, started.elapsed()),
        Err(err) => CheckFileReport {
            ok: false,
            file: display.clone(),
            kind: "unknown".to_owned(),
            machine_id: None,
            diagnostics: StructuredDiagnostic::from_compile_error(&display, &err),
            duration_ms: duration_ms_u64(started.elapsed()),
        },
    }
}

fn artifact_to_check_report(
    file: &str,
    artifact: CompiledArtifact,
    elapsed: Duration,
) -> CheckFileReport {
    let (kind, machine_id, diagnostics) = match artifact {
        CompiledArtifact::Chart(c) => {
            let diags = validate_chart_models(file, &c);
            ("statechart", Some(c.ir.id), diags)
        }
        CompiledArtifact::TestSuite(s) => ("test_suite", Some(s.chart.ir.id), Vec::new()),
        CompiledArtifact::EvalSuite(s) => {
            let diags = validate_chart_models(file, &s.chart);
            ("eval_suite", Some(s.chart.ir.id), diags)
        }
    };
    let ok = !diagnostics.iter().any(|d| d.severity == "error");
    CheckFileReport {
        ok,
        file: file.to_owned(),
        kind: kind.to_owned(),
        machine_id,
        diagnostics,
        duration_ms: duration_ms_u64(elapsed),
    }
}

/// External event supplied to [`run_chart_headless`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEventInput {
    pub event_type: String,
    #[serde(default)]
    pub payload: Value,
}

impl RunEventInput {
    /// Creates an event without payload (`Value::Null`).
    pub fn simple(event_type: impl Into<String>) -> Self {
        Self {
            event_type: event_type.into(),
            payload: Value::Null,
        }
    }

    /// Creates an event with a JSON payload.
    pub fn with_payload(event_type: impl Into<String>, payload: Value) -> Self {
        Self {
            event_type: event_type.into(),
            payload,
        }
    }
}

/// Execution options for [`run_chart_headless`].
#[derive(Clone, Default)]
pub struct HeadlessRunOptions {
    /// Optional launch input validated via `eval_initial_context_for_input` (or merged into initial context).
    pub input: Option<Value>,
    /// Ordered external events to dispatch.
    pub events: Vec<RunEventInput>,
    /// When `true`, execute asynchronously via [`StarnessActor`] even if no built-in async services are declared.
    pub force_async: bool,
    /// Optional custom host callbacks (defaults to [`HostCallbacks::with_builtins`] for async or [`HostCallbacks::new`] for sync).
    pub callbacks: Option<HostCallbacks>,
    /// Optional strict budget override merged onto the chart's budget.
    pub budget_override: Option<BudgetOverride>,
    /// Optional timeout for autonomous async execution.
    pub timeout: Option<Duration>,
}

/// Versioned machine-readable execution result emitted by `run_chart_headless` and `starness run --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunResult {
    pub schema_version: u32,
    pub ok: bool,
    pub machine_id: String,
    pub status: String,
    pub done: bool,
    pub final_states: Vec<String>,
    pub output: Value,
    pub context: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub usage: UsageReport,
    pub duration_ms: u64,
    pub transitions: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_events: Vec<starness_ir::AcceptedEventInfo>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub active_state_descriptions: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_wake_at_epoch_ms: Option<i64>,
    #[serde(default)]
    pub error_terminal: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_commands: Vec<String>,
}

impl RunResult {
    /// Builds an error [`RunResult`] for pre-execution failures (compile, input validation, preflight).
    pub fn from_error(machine_id: impl Into<String>, error: impl Into<String>, duration_ms: u64) -> Self {
        Self {
            schema_version: HEADLESS_SCHEMA_VERSION,
            ok: false,
            machine_id: machine_id.into(),
            status: MachineStatus::Error.as_str().to_owned(),
            done: false,
            final_states: Vec::new(),
            output: Value::Null,
            context: Value::Null,
            error: Some(error.into()),
            usage: UsageReport::default(),
            duration_ms,
            transitions: 0,
            accepted_events: Vec::new(),
            active_state_descriptions: std::collections::BTreeMap::new(),
            next_wake_at_epoch_ms: None,
            error_terminal: true,
            missing_secrets: Vec::new(),
            next_commands: Vec::new(),
        }
    }

    /// Builds a preflight missing-secrets error [`RunResult`] with structured secret names and
    /// actionable CLI recovery commands.
    pub fn from_missing_secrets(
        machine_id: impl Into<String>,
        error: impl Into<String>,
        missing_secrets: Vec<String>,
        next_commands: Vec<String>,
        duration_ms: u64,
    ) -> Self {
        let mut res = Self::from_error(machine_id, error, duration_ms);
        res.missing_secrets = missing_secrets;
        res.next_commands = next_commands;
        res
    }
}

/// Counts `TraceEvent::Transition` records in a captured trace history.
pub fn count_transitions(records: &[TraceRecord]) -> usize {
    records
        .iter()
        .filter(|r| matches!(r.event, TraceEvent::Transition { .. }))
        .count()
}

/// Executes a compiled statechart headlessly and returns a structured [`RunResult`].
///
/// Automatically routes execution to [`StarnessActor`] (async) when `options.force_async` is
/// `true` or the chart declares any built-in service invoke, any `after(...)` timer transition,
/// or any invoke registered as an async service on `options.callbacks`. Pure synchronous charts
/// execute on [`StarnessSyncRunner`].
pub async fn run_chart_headless(chart: &CompiledChart, options: HeadlessRunOptions) -> RunResult {
    let started = Instant::now();
    let machine_id = chart.ir.id.clone();

    let mut prepared = chart.clone();
    if prepared.context_init_callable.is_some() || prepared.input_record_type.is_some() {
        match eval_initial_context_for_input(&prepared, options.input.as_ref()) {
            Ok(ctx) => prepared.ir.context = ctx,
            Err(err) => {
                return RunResult::from_error(
                    machine_id,
                    format!("{err:#}"),
                    duration_ms_u64(started.elapsed()),
                );
            }
        }
    } else if let Some(raw_input) = options.input.as_ref() {
        if let Some(patch_map) = raw_input.as_object() {
            match &mut prepared.ir.context {
                Value::Object(ctx_map) => {
                    for (k, v) in patch_map {
                        ctx_map.insert(k.clone(), v.clone());
                    }
                }
                Value::Null => {
                    prepared.ir.context = Value::Object(patch_map.clone());
                }
                _ => {
                    return RunResult::from_error(
                        machine_id,
                        "cannot merge object launch input into non-object initial context",
                        duration_ms_u64(started.elapsed()),
                    );
                }
            }
        } else if !raw_input.is_null() {
            return RunResult::from_error(
                machine_id,
                "launch input must be a JSON object",
                duration_ms_u64(started.elapsed()),
            );
        }
    }

    let run_async = options.force_async || chart_requires_async(&prepared, options.callbacks.as_ref());

    if run_async {
        run_chart_headless_async(&prepared, options, started).await
    } else {
        run_chart_headless_sync(&prepared, options, started)
    }
}

fn run_chart_headless_sync(
    chart: &CompiledChart,
    options: HeadlessRunOptions,
    started: Instant,
) -> RunResult {
    let machine_id = chart.ir.id.clone();
    let mut callbacks = options.callbacks.unwrap_or_default();
    if let Some(budget) = options.budget_override {
        callbacks = callbacks.with_budget_override(budget);
    }

    let mut runner = match StarnessSyncRunner::start(chart, callbacks) {
        Ok(r) => r,
        Err(err) => {
            return RunResult::from_error(
                machine_id,
                err.to_string(),
                duration_ms_u64(started.elapsed()),
            );
        }
    };

    let mut run_error: Option<String> = None;
    for ev in &options.events {
        let res = if ev.payload.is_null() {
            runner.send(&ev.event_type)
        } else {
            runner.send_with_payload(&ev.event_type, ev.payload.clone())
        };
        if let Err(err) = res {
            run_error = Some(err.to_string());
            break;
        }
    }

    let output = match runner.resolved_output() {
        Ok(val) => val,
        Err(err) => {
            if run_error.is_none() {
                run_error = Some(err.to_string());
            }
            runner.output().clone()
        }
    };
    if run_error.is_none() && runner.status() == MachineStatus::Error {
        run_error = Some(
            runner
                .error()
                .unwrap_or("machine entered error state")
                .to_owned(),
        );
    }
    let status_enum = if run_error.is_some() {
        MachineStatus::Error
    } else {
        runner.status()
    };
    let done = runner.is_done();
    let final_states = runner.active_states();
    let next_wake_at_epoch_ms = if done {
        None
    } else {
        runner.snapshot().next_wake_at_epoch_ms()
    };
    let accepted_events = if done || status_enum == MachineStatus::Error {
        Vec::new()
    } else {
        chart.ir.accepted_events_for_active_states(&final_states)
    };
    let active_state_descriptions = chart.ir.active_state_descriptions(&final_states);
    let context = runner.context().clone();
    let usage = runner.usage_report();
    let hub = runner.trace_hub();
    hub.close();
    let transitions = count_transitions(&hub.history());
    let ok = run_error.is_none() && status_enum != MachineStatus::Error;
    let error_terminal = !ok || starness_ir::is_error_terminal_state(&final_states);

    RunResult {
        schema_version: HEADLESS_SCHEMA_VERSION,
        ok,
        machine_id,
        status: status_enum.as_str().to_owned(),
        done,
        final_states,
        output,
        context,
        error: run_error,
        usage,
        duration_ms: duration_ms_u64(started.elapsed()),
        transitions,
        accepted_events,
        active_state_descriptions,
        next_wake_at_epoch_ms,
        error_terminal,
        missing_secrets: Vec::new(),
        next_commands: Vec::new(),
    }
}

async fn run_chart_headless_async(
    chart: &CompiledChart,
    options: HeadlessRunOptions,
    started: Instant,
) -> RunResult {
    let machine_id = chart.ir.id.clone();
    let mut callbacks = options
        .callbacks
        .unwrap_or_else(HostCallbacks::with_builtins);
    if let Some(budget) = options.budget_override {
        callbacks = callbacks.with_budget_override(budget);
    }

    let actor = match StarnessActor::spawn(chart, callbacks) {
        Ok(a) => a,
        Err(err) => {
            return RunResult::from_error(
                machine_id,
                err.to_string(),
                duration_ms_u64(started.elapsed()),
            );
        }
    };

    let timeout = options.timeout.unwrap_or(Duration::from_secs(300));
    let deadline = tokio::time::Instant::now() + timeout;
    let remaining_timeout = || deadline.saturating_duration_since(tokio::time::Instant::now());
    let mut run_error: Option<String> = None;

    if !options.events.is_empty()
        && !actor.is_done()
        && active_states_have_autonomous_work(&chart.ir, &actor.active_states())
        && wait_until_quiescent_or_done(&actor, chart, remaining_timeout())
            .await
            .is_err()
    {
        run_error = Some(format!("execution timed out after {}s", timeout.as_secs()));
    }

    if run_error.is_none() {
        for ev in &options.events {
            if actor.is_done() {
                break;
            }
            let res = if ev.payload.is_null() {
                actor.send(&ev.event_type).await
            } else {
                actor
                    .send_with_payload(&ev.event_type, ev.payload.clone())
                    .await
            };
            if let Err(err) = res {
                run_error = Some(err.to_string());
                break;
            }
            if wait_until_quiescent_or_done(&actor, chart, remaining_timeout())
                .await
                .is_err()
            {
                run_error = Some(format!("execution timed out after {}s", timeout.as_secs()));
                break;
            }
        }
    }

    if run_error.is_none()
        && !actor.is_done()
        && active_states_have_autonomous_work(&chart.ir, &actor.active_states())
        && wait_until_quiescent_or_done(&actor, chart, remaining_timeout())
            .await
            .is_err()
    {
        run_error = Some(format!("execution timed out after {}s", timeout.as_secs()));
    }

    let view = actor.subscribe().borrow().clone();
    if run_error.is_none()
        && let Some(err) = view.error()
    {
        run_error = Some(err.to_owned());
    }

    let output = match actor.resolved_output().await {
        Ok(val) => val,
        Err(err) => {
            if run_error.is_none() {
                run_error = Some(err.to_string());
            }
            actor.output()
        }
    };
    let status_enum = if run_error.is_some() {
        MachineStatus::Error
    } else {
        view.status()
    };
    let done = actor.is_done();
    let final_states = actor.active_states();
    let next_wake_at_epoch_ms = if done {
        None
    } else {
        actor
            .snapshot()
            .await
            .ok()
            .and_then(|s| s.next_wake_at_epoch_ms())
    };
    let accepted_events = if done || status_enum == MachineStatus::Error {
        Vec::new()
    } else {
        chart.ir.accepted_events_for_active_states(&final_states)
    };
    let active_state_descriptions = chart.ir.active_state_descriptions(&final_states);
    let context = actor.context().await.unwrap_or(Value::Null);
    let usage = actor.usage_report();
    actor.stop().await;
    let hub = actor.trace_hub();
    hub.close();
    let transitions = hub.transition_count();
    let ok = run_error.is_none() && status_enum != MachineStatus::Error;
    let error_terminal = !ok || starness_ir::is_error_terminal_state(&final_states);

    RunResult {
        schema_version: HEADLESS_SCHEMA_VERSION,
        ok,
        machine_id,
        status: status_enum.as_str().to_owned(),
        done,
        final_states,
        output,
        context,
        error: run_error,
        usage,
        duration_ms: duration_ms_u64(started.elapsed()),
        transitions,
        accepted_events,
        active_state_descriptions,
        next_wake_at_epoch_ms,
        error_terminal,
        missing_secrets: Vec::new(),
        next_commands: Vec::new(),
    }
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

fn chart_requires_async(chart: &CompiledChart, callbacks: Option<&HostCallbacks>) -> bool {
    fn walk(
        states: &indexmap::IndexMap<starness_ir::StateId, starness_ir::StateNodeDef>,
        callbacks: Option<&HostCallbacks>,
    ) -> bool {
        for node in states.values() {
            if !node.after().is_empty() {
                return true;
            }
            for inv in node.invoke() {
                let service_ref = inv.service_ref();
                if service_ref.builtin().is_some()
                    || callbacks.is_some_and(|cb| cb.has_async_service(service_ref.as_service_name()))
                {
                    return true;
                }
            }
            if let Some(children) = node.children()
                && walk(children, callbacks)
            {
                return true;
            }
        }
        false
    }
    walk(&chart.ir.states, callbacks)
}

/// Request payload for [`complete_llm_headless`], executing `@starness/llm` directly
/// without temporary `.star` files or subprocesses.
///
/// Security invariants:
/// - `api_key` is redacted in `Debug` output, omitted during `Serialize` (`skip_serializing`),
///   and registered with [`ExecCtx`] secret scrubbing before calling the driver so upstream
///   errors echoing credentials cannot leak raw key material.
/// - `temperature` and `top_p` must be finite (`NaN` and `±Infinity` are rejected).
/// - `tool_choice` accepts `"auto"`, `"none"`, `"required"`, or a concrete tool name.
#[derive(Clone, Serialize, Deserialize)]
pub struct LlmCompletionRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<CanonicalMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip)]
    pub api_key: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,
}

impl fmt::Debug for LlmCompletionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmCompletionRequest")
            .field("model", &self.model)
            .field("system", &self.system)
            .field("prompt", &self.prompt)
            .field("messages", &self.messages)
            .field("schema", &self.schema)
            .field("endpoint", &self.endpoint)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("top_p", &self.top_p)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("timeout_ms", &self.timeout_ms)
            .field("stream", &self.stream)
            .field("billing", &self.billing)
            .field("pricing", &self.pricing)
            .field("context", &self.context)
            .field("tools", &self.tools)
            .field("tool_choice", &self.tool_choice)
            .finish()
    }
}

impl LlmCompletionRequest {
    fn to_driver_input(&self) -> anyhow::Result<Value> {
        let model_trimmed = self.model.trim();
        if model_trimmed.is_empty() {
            bail!("`LlmCompletionRequest.model` must not be empty");
        }
        let mut model_map = Map::new();
        model_map.insert("model".to_owned(), Value::String(model_trimmed.to_owned()));
        if let Some(ep) = &self.endpoint {
            model_map.insert("endpoint".to_owned(), Value::String(ep.clone()));
        }
        if let Some(key) = self
            .api_key
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
        {
            model_map.insert("api_key".to_owned(), Value::String(key.to_owned()));
        }
        if let Some(temp) = self.temperature {
            if !temp.is_finite() {
                bail!("`LlmCompletionRequest.temperature` must be a finite number");
            }
            model_map.insert("temperature".to_owned(), serde_json::json!(temp));
        }
        if let Some(max_tok) = self.max_tokens {
            model_map.insert("max_tokens".to_owned(), serde_json::json!(max_tok));
        }
        if let Some(top_p) = self.top_p {
            if !top_p.is_finite() {
                bail!("`LlmCompletionRequest.top_p` must be a finite number");
            }
            model_map.insert("top_p".to_owned(), serde_json::json!(top_p));
        }
        if let Some(effort) = &self.reasoning_effort {
            model_map.insert("reasoning_effort".to_owned(), Value::String(effort.clone()));
        }
        if let Some(billing) = &self.billing {
            model_map.insert("billing".to_owned(), Value::String(billing.clone()));
        }
        if let Some(pricing) = &self.pricing {
            model_map.insert("pricing".to_owned(), pricing.clone());
        }

        let mut input = Map::new();
        input.insert("model".to_owned(), Value::Object(model_map));
        input.insert("stream".to_owned(), Value::Bool(self.stream));
        if let Some(sys) = &self.system {
            input.insert("system".to_owned(), Value::String(sys.clone()));
        }
        if let Some(prompt) = &self.prompt {
            input.insert("prompt".to_owned(), Value::String(prompt.clone()));
        }
        if !self.messages.is_empty() {
            let msgs = serde_json::to_value(&self.messages)
                .context("failed serializing `LlmCompletionRequest.messages`")?;
            input.insert("messages".to_owned(), msgs);
        }
        if let Some(schema) = &self.schema {
            input.insert("schema".to_owned(), schema.clone());
        }
        if let Some(timeout_ms) = self.timeout_ms {
            input.insert("timeout_ms".to_owned(), serde_json::json!(timeout_ms));
        }
        if let Some(ctx) = &self.context {
            input.insert("context".to_owned(), ctx.clone());
        }
        if let Some(tools) = &self.tools {
            input.insert("tools".to_owned(), tools.clone());
        }
        if let Some(tc) = &self.tool_choice {
            input.insert("tool_choice".to_owned(), Value::String(tc.clone()));
        }
        Ok(Value::Object(input))
    }
}

/// Structured tool call returned by [`complete_llm_headless`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// Versioned structured result returned by [`complete_llm_headless`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmCompletionResult {
    pub schema_version: u32,
    pub ok: bool,
    #[serde(default)]
    pub provider: String,
    pub model: String,
    pub message: CanonicalMessage,
    pub text: String,
    /// Parsed structured JSON output when `schema` was requested and the turn did not invoke tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<LlmToolCall>,
    pub usage: UsageReport,
    pub duration_ms: u64,
}

/// Invokes `@starness/llm` headlessly through `callbacks` without creating temporary `.star`
/// files or spawning subprocesses.
///
/// Dispatch precedence:
/// 1. Custom async service registered on `callbacks` for `BuiltinService::Llm`.
/// 2. Attached `EffectDriver` on `callbacks`.
/// 3. Built-in `crate::builtins::llm::execute_llm`.
///
/// Note on OS keychain scoping: the invocation attaches a [`TraceHub`] with machine id
/// `"headless_llm"`, so keychain credential fallbacks look up `headless_llm/<ENV_NAME>`.
pub async fn complete_llm_headless(
    req: LlmCompletionRequest,
    callbacks: Arc<HostCallbacks>,
) -> anyhow::Result<LlmCompletionResult> {
    let started = Instant::now();
    let driver_input = req.to_driver_input()?;

    let hub = TraceHub::new("headless_llm", std::collections::HashMap::new());
    if let Some(budget) = &callbacks.budget_override {
        hub.apply_budget_override(budget);
    }
    let exec = ExecCtx::new(
        Some(Arc::clone(&hub)),
        Some(InvokeMeta {
            invoke_id: "headless_llm_0".to_owned(),
            state: "headless_llm".to_owned(),
            src: BuiltinService::Llm.service_name().to_owned(),
            ordinal: 0,
            branch_name: None,
        }),
    );
    if let Some(raw_key) = req
        .api_key
        .as_ref()
        .map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty())
    {
        exec.register_secret_redaction(SecretString::from(raw_key.to_owned()), "<secret:api_key>");
    }

    let raw_out = if let Some(ms) = req.timeout_ms {
        match tokio::time::timeout(Duration::from_millis(ms), callbacks.dispatch_llm(&exec, driver_input)).await {
            Ok(res) => res,
            Err(_) => Err(anyhow::anyhow!("headless LLM completion timed out after {ms}ms")),
        }
    } else {
        callbacks.dispatch_llm(&exec, driver_input).await
    };
    let scrubbed_res = exec.scrub_outcome(raw_out);
    let usage = hub.usage_report();
    hub.close();
    let out = scrubbed_res?;

    let provider = out
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let model = out
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(req.model.as_str())
        .to_owned();
    let text = out
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let reasoning = out
        .get("reasoning")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let stop_reason = out
        .get("stop_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let tool_calls: Vec<LlmToolCall> = match out.get("tool_calls") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .enumerate()
            .map(|(i, v)| {
                serde_json::from_value::<LlmToolCall>(v.clone())
                    .with_context(|| format!("invalid `tool_calls[{i}]` in `@starness/llm` response"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        Some(_) => bail!("`@starness/llm` response field `tool_calls` must be an array"),
    };
    let message: CanonicalMessage = serde_json::from_value(
        out.get("message")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("`@starness/llm` response missing `message`"))?,
    )
    .context("failed deserializing canonical assistant message from `@starness/llm`")?;
    let structured = if tool_calls.is_empty() {
        out.get("structured").filter(|v| !v.is_null()).cloned()
    } else {
        None
    };

    Ok(LlmCompletionResult {
        schema_version: HEADLESS_SCHEMA_VERSION,
        ok: true,
        provider,
        model,
        message,
        text,
        structured,
        reasoning,
        stop_reason,
        tool_calls,
        usage,
        duration_ms: duration_ms_u64(started.elapsed()),
    })
}

/// Converts a [`Duration`] to milliseconds, saturating at `u64::MAX`.
pub fn duration_ms_u64(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use starness_starlark::compile_starlark_str;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn check_source_reports_valid_chart_and_spanned_errors() {
        let valid = check_source(
            "ok.star",
            r#"
S = state_space("idle", "done")
chart = statechart(
    id = "ok_chart",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(),
    },
)
"#,
            None,
        );
        assert!(valid.ok);
        assert_eq!(valid.kind, "statechart");
        assert_eq!(valid.machine_id.as_deref(), Some("ok_chart"));
        assert!(valid.diagnostics.is_empty());

        let syntax_bad = check_source("syntax_bad.star", "def broken(\n", None);
        assert!(!syntax_bad.ok);
        assert_eq!(syntax_bad.diagnostics.len(), 1);
        let d = &syntax_bad.diagnostics[0];
        assert_eq!(d.severity, "error");
        assert_eq!(d.code.as_deref(), Some("parse-error"));
        assert!(!d.message.is_empty());
        assert!(d.line.is_some());
        assert!(d.column.is_some());

        let ir_bad = check_source(
            "ir_bad.star",
            r#"
S = state_space("idle", "ghost")
chart = statechart(
    id = "bad_ir",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.ghost)]),
    },
)
"#,
            None,
        );
        assert!(!ir_bad.ok);
        assert!(!ir_bad.diagnostics.is_empty());
        let d = &ir_bad.diagnostics[0];
        assert_eq!(d.severity, "error");
        assert_eq!(d.code.as_deref(), Some("unknown-target"));
        assert!(d.message.contains("ghost"));
        assert!(d.line.is_some());
        assert!(d.column.is_some());
        assert!(d.help.is_some());
    }

    #[test]
    fn check_file_validates_on_disk_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/order_workflow.star");
        let report = check_file(&path, None);
        assert!(report.ok, "unexpected diagnostics: {:?}", report.diagnostics);
        assert_eq!(report.kind, "statechart");
        assert_eq!(report.machine_id.as_deref(), Some("order_workflow"));
    }

    #[tokio::test]
    async fn run_chart_headless_supports_sync_async_typed_input_and_errors() {
        let src = r#"
Input = record(user = str, factor = int)
Ctx = record(user = str, total = int)
S = state_space("idle", "done")

def init_ctx(inp: Input) -> Ctx:
    return Ctx(user = inp.user, total = inp.factor * 2)

def add_val(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, total = ctx.total + int(ev.get("n", 0)))

chart = statechart(
    id = "headless_calc",
    initial = S.idle,
    input = Input,
    context = init_ctx,
    states = {
        S.idle: state(
            on = [transition(event = "FINISH", target = S.done, assign = add_val)],
        ),
        S.done: final_state(output = lambda ctx: {"sum": ctx.total, "user": ctx.user}),
    },
)
"#;
        let chart = compile_starlark_str("headless_calc.star", src, None).unwrap();

        // Sync execution
        let sync_res = run_chart_headless(
            &chart,
            HeadlessRunOptions {
                input: Some(json!({"user": "alice", "factor": 5})),
                events: vec![RunEventInput::with_payload("FINISH", json!({"n": 7}))],
                force_async: false,
                ..Default::default()
            },
        )
        .await;
        assert!(sync_res.ok, "sync error: {:?}", sync_res.error);
        assert_eq!(sync_res.schema_version, HEADLESS_SCHEMA_VERSION);
        assert_eq!(sync_res.machine_id, "headless_calc");
        assert_eq!(sync_res.status, "done");
        assert!(sync_res.done);
        assert_eq!(sync_res.final_states, vec!["done"]);
        assert_eq!(sync_res.output, json!({"sum": 17, "user": "alice"}));
        assert_eq!(sync_res.context, json!({"user": "alice", "total": 17}));
        assert!(sync_res.transitions >= 1);

        // Async execution
        let async_res = run_chart_headless(
            &chart,
            HeadlessRunOptions {
                input: Some(json!({"user": "bob", "factor": 3})),
                events: vec![RunEventInput::with_payload("FINISH", json!({"n": 4}))],
                force_async: true,
                ..Default::default()
            },
        )
        .await;
        assert!(async_res.ok, "async error: {:?}", async_res.error);
        assert_eq!(async_res.status, "done");
        assert!(async_res.done);
        assert_eq!(async_res.final_states, vec!["done"]);
        assert_eq!(async_res.output, json!({"sum": 10, "user": "bob"}));
        assert!(async_res.transitions >= 1);

        // Error path: invalid typed input
        let err_res = run_chart_headless(
            &chart,
            HeadlessRunOptions {
                input: Some(json!({"user": "bad", "factor": "not-an-int"})),
                ..Default::default()
            },
        )
        .await;
        assert!(!err_res.ok);
        assert_eq!(err_res.status, "error");
        assert!(!err_res.done);
        assert!(err_res.error.is_some());
    }

    #[tokio::test]
    async fn complete_llm_headless_invokes_driver_directly_against_mock_openai_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req_text.starts_with("POST /v1/responses "),
                "unexpected request:\n{req_text}"
            );

            let body = json!({
                "id": "resp_headless_1",
                "object": "response",
                "model": "gpt-6-luna",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "id": "msg_headless_1",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": "{\"verdict\":\"approve\",\"confidence\":0.95}",
                        "annotations": []
                    }]
                }],
                "usage": {
                    "input_tokens": 24,
                    "output_tokens": 12,
                    "total_tokens": 36
                }
            })
            .to_string();

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let result = complete_llm_headless(
            LlmCompletionRequest {
                model: "gpt-6-luna".to_owned(),
                system: Some("Return JSON.".to_owned()),
                prompt: Some("Check item".to_owned()),
                messages: Vec::new(),
                schema: Some(json!({
                    "name": "Verdict",
                    "schema": {
                        "type": "object",
                        "properties": {
                            "verdict": { "type": "string" },
                            "confidence": { "type": "number" }
                        },
                        "required": ["verdict", "confidence"],
                        "additionalProperties": false
                    }
                })),
                endpoint: Some(format!("http://{addr}/v1")),
                api_key: None,
                temperature: Some(0.0),
                max_tokens: Some(64),
                top_p: None,
                reasoning_effort: None,
                timeout_ms: Some(5000),
                stream: false,
                billing: Some("local".to_owned()),
                pricing: None,
                context: None,
                tools: None,
                tool_choice: None,
            },
            Arc::new(HostCallbacks::with_builtins()),
        )
        .await
        .expect("complete_llm_headless should succeed");

        server.await.unwrap();

        assert_eq!(result.schema_version, HEADLESS_SCHEMA_VERSION);
        assert!(result.ok);
        assert_eq!(result.provider, "openai_resp");
        assert_eq!(result.model, "gpt-6-luna");
        assert_eq!(result.text, "{\"verdict\":\"approve\",\"confidence\":0.95}");
        assert_eq!(result.message.text(), result.text);
        assert_eq!(
            result.structured,
            Some(json!({"verdict": "approve", "confidence": 0.95}))
        );
        assert_eq!(result.usage.totals.tokens.input_tokens, 24);
        assert_eq!(result.usage.totals.tokens.output_tokens, 12);
        assert_eq!(result.usage.totals.tokens.total_tokens, 36);
    }

    fn base_llm_req(endpoint: String) -> LlmCompletionRequest {
        LlmCompletionRequest {
            model: "gpt-6-luna".to_owned(),
            system: Some("Be concise.".to_owned()),
            prompt: Some("Say hi".to_owned()),
            messages: Vec::new(),
            schema: None,
            endpoint: Some(endpoint),
            api_key: None,
            temperature: Some(0.0),
            max_tokens: Some(64),
            top_p: None,
            reasoning_effort: None,
            timeout_ms: Some(5000),
            stream: false,
            billing: Some("local".to_owned()),
            pricing: None,
            context: None,
            tools: None,
            tool_choice: None,
        }
    }

    #[test]
    fn check_source_handles_spaces_in_paths_multiline_errors_eval_blanks_and_models() {
        // Space in path + syntax error
        let space_syntax = check_source(
            "/tmp/my workflows/bad syntax.star",
            "def broken(\n    x,\n",
            None,
        );
        assert!(!space_syntax.ok);
        assert_eq!(space_syntax.diagnostics.len(), 1);
        let d = &space_syntax.diagnostics[0];
        assert_eq!(d.code.as_deref(), Some("parse-error"));
        assert_eq!(d.file.as_deref(), Some("/tmp/my workflows/bad syntax.star"));
        assert!(d.line.is_some() && d.column.is_some());

        // Multiple static type errors preserve separate diagnostics and exact spans
        let multi_ty = check_source(
            "/tmp/my workflows/multi ty.star",
            r#"
def f(x: int) -> str:
    return x

def g(y: str) -> int:
    return y
"#,
            None,
        );
        assert!(!multi_ty.ok);
        assert_eq!(
            multi_ty.diagnostics.len(),
            2,
            "expected 2 distinct typecheck diagnostics, got: {:?}",
            multi_ty.diagnostics
        );
        for diag in &multi_ty.diagnostics {
            assert_eq!(diag.code.as_deref(), Some("typecheck-error"));
            assert_eq!(diag.file.as_deref(), Some("/tmp/my workflows/multi ty.star"));
            assert!(diag.line.is_some() && diag.column.is_some());
        }

        // Single eval traceback containing blank lines stays one diagnostic
        let eval_blank = check_source(
            "/tmp/my workflows/eval blank.star",
            r#"
fail("line one\n\nline two")
"#,
            None,
        );
        assert!(!eval_blank.ok);
        assert_eq!(eval_blank.diagnostics.len(), 1);
        assert_eq!(eval_blank.diagnostics[0].code.as_deref(), Some("eval-error"));
        assert_eq!(
            eval_blank.diagnostics[0].file.as_deref(),
            Some("/tmp/my workflows/eval blank.star")
        );

        // Model catalog parity: decision-only model in invoke_llm fails with model-error
        let bad_model = check_source(
            "bad_model.star",
            r#"
load("@starness/llm", "invoke_llm")
S = state_space("ask", "done")
chart = statechart(
    id = "bad_llm_model",
    initial = S.ask,
    states = {
        S.ask: state(
            invoke = invoke_llm(model = "typesafe/jev-1.14", prompt = "hi", on_done = S.done),
        ),
        S.done: final_state(),
    },
)
"#,
            None,
        );
        assert!(!bad_model.ok);
        assert!(
            bad_model
                .diagnostics
                .iter()
                .any(|d| d.severity == "error" && d.code.as_deref() == Some("model-error")),
            "expected model-error, got: {:?}",
            bad_model.diagnostics
        );

        // Unknown model ID emits warning while keeping ok = true
        let warn_model = check_source(
            "warn_model.star",
            r#"
load("@starness/llm", "invoke_llm")
S = state_space("ask", "done")
chart = statechart(
    id = "warn_llm_model",
    initial = S.ask,
    states = {
        S.ask: state(
            invoke = invoke_llm(model = "local-finetune-xyz-999", prompt = "hi", on_done = S.done),
        ),
        S.done: final_state(),
    },
)
"#,
            None,
        );
        assert!(warn_model.ok, "unexpected error: {:?}", warn_model.diagnostics);
        assert!(
            warn_model
                .diagnostics
                .iter()
                .any(|d| d.severity == "warning" && d.code.as_deref() == Some("model-warning")),
            "expected model-warning, got: {:?}",
            warn_model.diagnostics
        );
    }

    #[tokio::test]
    async fn run_chart_headless_covers_init_invoke_null_ctx_timers_and_final_errors() {
        // 1. Initial-state autonomous invoke settles before options.events[0]
        let init_invoke_chart = compile_starlark_str(
            "init_invoke.star",
            r#"
S = state_space("boot", "ready", "done")
chart = statechart(
    id = "init_invoke_headless",
    initial = S.boot,
    context = {"booted": False},
    states = {
        S.boot: state(
            invoke = invoke(
                src = "boot_svc",
                on_done = outcome(
                    target = S.ready,
                    assign = lambda ctx, ev: update(ctx, booted = True),
                ),
            ),
        ),
        S.ready: state(
            on = [transition(event = "FINISH", target = S.done)],
        ),
        S.done: final_state(output = lambda ctx: {"booted": ctx["booted"]}),
    },
)
"#,
            None,
        )
        .unwrap();
        let res = run_chart_headless(
            &init_invoke_chart,
            HeadlessRunOptions {
                events: vec![RunEventInput::simple("FINISH")],
                callbacks: Some(HostCallbacks::new().on_async_service(
                    "boot_svc",
                    |_exec, _ctx, _inp| async {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        Ok(json!({"ok": true}))
                    },
                )),
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
        )
        .await;
        assert!(res.ok, "expected ok, got error: {:?}", res.error);
        assert_eq!(res.final_states, vec!["done"]);
        assert_eq!(res.output, json!({"booted": true}));

        // 2. Null default context merges object launch input cleanly (sync & async parity)
        let null_ctx_chart = compile_starlark_str(
            "null_ctx.star",
            r#"
S = state_space("idle", "done")
chart = statechart(
    id = "null_ctx_chart",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(output = lambda ctx: ctx),
    },
)
"#,
            None,
        )
        .unwrap();
        let sync_null = run_chart_headless(
            &null_ctx_chart,
            HeadlessRunOptions {
                input: Some(json!({"k": "v"})),
                events: vec![RunEventInput::simple("GO")],
                force_async: false,
                ..Default::default()
            },
        )
        .await;
        let async_null = run_chart_headless(
            &null_ctx_chart,
            HeadlessRunOptions {
                input: Some(json!({"k": "v"})),
                events: vec![RunEventInput::simple("GO")],
                force_async: true,
                ..Default::default()
            },
        )
        .await;
        assert!(sync_null.ok && async_null.ok);
        assert_eq!(sync_null.context, json!({"k": "v"}));
        assert_eq!(async_null.context, json!({"k": "v"}));
        assert_eq!(sync_null.output, async_null.output);
        assert_eq!(sync_null.transitions, async_null.transitions);

        // 3. after(...) timer chart routes to async automatically even with force_async = false
        let timer_chart = compile_starlark_str(
            "timer_auto_async.star",
            r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "timer_auto_async",
    initial = S.waiting,
    states = {
        S.waiting: state(after = [after(delay = 20, target = S.done)]),
        S.done: final_state(output = {"fired": True}),
    },
)
"#,
            None,
        )
        .unwrap();
        let timer_res = run_chart_headless(
            &timer_chart,
            HeadlessRunOptions {
                force_async: false,
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
        )
        .await;
        assert!(timer_res.ok, "timer error: {:?}", timer_res.error);
        assert!(timer_res.done);
        assert_eq!(timer_res.final_states, vec!["done"]);
        assert_eq!(timer_res.output, json!({"fired": true}));

        // 4. Failing final output callable surfaces ok = false and error text in sync & async
        let bad_output_chart = compile_starlark_str(
            "bad_output.star",
            r#"
S = state_space("idle", "done")
def boom(ctx):
    fail("output exploded")
chart = statechart(
    id = "bad_output",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(output = boom),
    },
)
"#,
            None,
        )
        .unwrap();
        for force_async in [false, true] {
            let bad = run_chart_headless(
                &bad_output_chart,
                HeadlessRunOptions {
                    events: vec![RunEventInput::simple("GO")],
                    force_async,
                    ..Default::default()
                },
            )
            .await;
            assert!(!bad.ok, "expected failure when force_async={force_async}");
            assert_eq!(bad.status, "error");
            assert!(
                bad.error
                    .as_deref()
                    .is_some_and(|e| e.contains("output exploded")),
                "unexpected error for force_async={force_async}: {:?}",
                bad.error
            );
        }
    }

    #[tokio::test]
    async fn complete_llm_headless_scrubs_secrets_redacts_debug_and_rejects_non_finite() {
        let secret_key = "sk-secret-do-not-leak-9999";
        let mut req = base_llm_req("http://127.0.0.1:9/v1".to_owned());
        req.api_key = Some(SecretString::from(secret_key.to_owned()));

        let debug_str = format!("{req:?}");
        assert!(!debug_str.contains(secret_key), "Debug leaked api_key: {debug_str}");
        assert!(debug_str.contains("<redacted>"));

        let serialized = serde_json::to_string(&req).unwrap();
        assert!(
            !serialized.contains(secret_key) && !serialized.contains("api_key"),
            "Serialize leaked api_key: {serialized}"
        );

        let mut bad_temp = base_llm_req("http://127.0.0.1:9/v1".to_owned());
        bad_temp.temperature = Some(f64::NAN);
        let err = complete_llm_headless(bad_temp, Arc::new(HostCallbacks::with_builtins()))
            .await
            .expect_err("NaN temperature must fail");
        assert!(err.to_string().contains("finite"));

        let mut bad_top_p = base_llm_req("http://127.0.0.1:9/v1".to_owned());
        bad_top_p.top_p = Some(f64::INFINITY);
        let err = complete_llm_headless(bad_top_p, Arc::new(HostCallbacks::with_builtins()))
            .await
            .expect_err("Infinite top_p must fail");
        assert!(err.to_string().contains("finite"));

        // Mock server returns HTTP 401 echoing the Authorization header token
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let echoed = req_text
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or("missing");
            let body = json!({ "error": { "message": format!("bad auth: {echoed}") } }).to_string();
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let mut auth_req = base_llm_req(format!("http://{addr}/v1"));
        auth_req.api_key = Some(SecretString::from(secret_key.to_owned()));
        let err = complete_llm_headless(auth_req, Arc::new(HostCallbacks::with_builtins()))
            .await
            .expect_err("401 must return error");
        server.await.unwrap();
        let rendered = format!("{err:#}");
        assert!(
            !rendered.contains(secret_key),
            "secret leaked in error message: {rendered}"
        );
        assert!(
            rendered.contains("<secret:api_key>"),
            "expected placeholder in error: {rendered}"
        );
    }

    #[tokio::test]
    async fn complete_llm_headless_stream_parity_tool_calls_callbacks_and_budget() {
        // 1. Streaming vs non-streaming parity over real mock HTTP Responses API
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await.unwrap();
                if idx == 0 {
                    let body = json!({
                        "id": "resp_sync",
                        "object": "response",
                        "model": "gpt-6-luna",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "id": "msg_1",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{ "type": "output_text", "text": "hello parity", "annotations": [] }]
                        }],
                        "usage": { "input_tokens": 11, "output_tokens": 5, "total_tokens": 16 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    let sse = concat!(
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello \"}\n\n",
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"parity\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_stream\",\"object\":\"response\",\"model\":\"gpt-6-luna\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"msg_2\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello parity\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":11,\"output_tokens\":5,\"total_tokens\":16}}}\n\n",
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let mut req_ns = base_llm_req(format!("http://{addr}/v1"));
        req_ns.stream = false;
        let res_ns = complete_llm_headless(req_ns, Arc::new(HostCallbacks::with_builtins()))
            .await
            .expect("non-streaming call");
        let mut req_s = base_llm_req(format!("http://{addr}/v1"));
        req_s.stream = true;
        let res_s = complete_llm_headless(req_s, Arc::new(HostCallbacks::with_builtins()))
            .await
            .expect("streaming call");
        server.await.unwrap();

        assert_eq!(res_ns.provider, res_s.provider);
        assert_eq!(res_ns.model, res_s.model);
        assert_eq!(res_ns.text, "hello parity");
        assert_eq!(res_s.text, "hello parity");
        assert_eq!(res_ns.message.text(), res_s.message.text());
        assert_eq!(res_ns.usage.totals.tokens, res_s.usage.totals.tokens);

        // 2. Tool-calling wire E2E verifying request body carries tools/tool_choice and result keeps tool_calls
        let tool_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tool_addr = tool_listener.local_addr().unwrap();
        let tool_server = tokio::spawn(async move {
            let (mut sock, _) = tool_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            let body_part = raw.split("\r\n\r\n").nth(1).unwrap_or("");
            let req_json: Value = serde_json::from_str(body_part).expect("valid request JSON");
            assert!(req_json.get("tools").is_some(), "missing tools: {req_json}");
            assert_eq!(req_json.get("tool_choice"), Some(&json!("required")));

            let resp_body = json!({
                "id": "resp_tool_1",
                "object": "response",
                "model": "gpt-6-luna",
                "status": "completed",
                "output": [{
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{\"id\":42}"
                }],
                "usage": { "input_tokens": 20, "output_tokens": 8, "total_tokens": 28 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let mut tool_req = base_llm_req(format!("http://{tool_addr}/v1"));
        tool_req.tools = Some(json!([{
            "name": "lookup",
            "description": "Lookup item",
            "schema": { "type": "object", "properties": { "id": { "type": "integer" } } }
        }]));
        tool_req.tool_choice = Some("required".to_owned());
        let tool_res = complete_llm_headless(tool_req, Arc::new(HostCallbacks::with_builtins()))
            .await
            .expect("tool call response");
        tool_server.await.unwrap();

        assert_eq!(tool_res.provider, "openai_resp");
        assert_eq!(tool_res.tool_calls.len(), 1);
        assert_eq!(tool_res.tool_calls[0].id, "call_1");
        assert_eq!(tool_res.tool_calls[0].name, "lookup");
        assert_eq!(tool_res.tool_calls[0].args, json!({"id": 42}));

        // 3. HostCallbacks override + hard budget override
        let custom_cb = HostCallbacks::new().on_async_service(
            BuiltinService::Llm.service_name(),
            |exec, _ctx, _input| async move {
                exec.report_usage(crate::usage::UsageSample {
                    provider: "mock".to_owned(),
                    model: "gpt-6-luna".to_owned(),
                    billing: starness_ir::ResolvedBilling::Local,
                    tokens: starness_ir::TokenUsage {
                        input_tokens: 15,
                        output_tokens: 5,
                        total_tokens: 20,
                        ..Default::default()
                    },
                    metered_cost_usd: None,
                    equivalent_cost_usd: None,
                    cost_source: starness_ir::CostSource::Unpriced,
                })?;
                Ok(json!({
                    "provider": "mock",
                    "model": "gpt-6-luna",
                    "text": "from callback",
                    "reasoning": "thought",
                    "stop_reason": "stop",
                    "tool_calls": [],
                    "message": serde_json::to_value(CanonicalMessage::assistant_text("from callback")).unwrap()
                }))
            },
        );
        let cb_res = complete_llm_headless(
            base_llm_req("http://127.0.0.1:9/v1".to_owned()),
            Arc::new(custom_cb.clone()),
        )
        .await
        .expect("custom callback should intercept complete_llm_headless");
        assert_eq!(cb_res.provider, "mock");
        assert_eq!(cb_res.text, "from callback");
        assert_eq!(cb_res.reasoning.as_deref(), Some("thought"));
        assert_eq!(cb_res.stop_reason.as_deref(), Some("stop"));

        let capped_cb = custom_cb.with_budget_override(BudgetOverride {
            max_tokens: Some(10),
            ..Default::default()
        });
        let budget_err = complete_llm_headless(
            base_llm_req("http://127.0.0.1:9/v1".to_owned()),
            Arc::new(capped_cb),
        )
        .await
        .expect_err("budget cap of 10 tokens must fail on 20-token call");
        assert!(
            budget_err.to_string().to_ascii_lowercase().contains("budget"),
            "unexpected budget error: {budget_err:#}"
        );
    }

    mod prop {
        use proptest::prelude::*;
        use super::*;

        proptest! {
            #[test]
            fn headless_contracts_round_trip_under_arbitrary_precision(
                dur in any::<u64>(),
                transitions in 0usize..10_000,
                in_tok in 0u64..1_000_000_000,
                out_tok in 0u64..1_000_000_000,
                temp in -1000.0f64..1000.0f64,
                secret in "[a-zA-Z0-9_-]{4,24}",
                text in "[ -~]{0,40}",
            ) {
                let suite = CheckSuiteReport::from_files(
                    vec![CheckFileReport {
                        ok: false,
                        file: "dir with spaces/a.star".to_owned(),
                        kind: "statechart".to_owned(),
                        machine_id: Some("m".to_owned()),
                        diagnostics: vec![StructuredDiagnostic::error(
                            Some("unknown-target"),
                            text.clone(),
                            Some("dir with spaces/a.star"),
                            Some(3),
                            Some(7),
                            Some("fix it"),
                        )],
                        duration_ms: dur,
                    }],
                    dur,
                );
                let decoded_suite: CheckSuiteReport =
                    serde_json::from_str(&serde_json::to_string(&suite).unwrap()).unwrap();
                prop_assert_eq!(decoded_suite, suite);

                let ev = RunEventInput::with_payload("EV", json!({"big": dur, "text": text.clone()}));
                let decoded_ev: RunEventInput =
                    serde_json::from_str(&serde_json::to_string(&ev).unwrap()).unwrap();
                prop_assert_eq!(decoded_ev, ev);

                let mut usage = UsageReport::default();
                usage.totals.tokens.input_tokens = in_tok;
                usage.totals.tokens.output_tokens = out_tok;
                usage.totals.tokens.total_tokens = in_tok + out_tok;
                let run = RunResult {
                    schema_version: HEADLESS_SCHEMA_VERSION,
                    ok: true,
                    machine_id: "m".to_owned(),
                    status: "done".to_owned(),
                    done: true,
                    final_states: vec!["done".to_owned()],
                    output: json!({"n": dur}),
                    context: json!({"t": text.clone()}),
                    error: None,
                    usage: usage.clone(),
                    duration_ms: dur,
                    transitions,
                    accepted_events: Vec::new(),
                    active_state_descriptions: std::collections::BTreeMap::new(),
                    next_wake_at_epoch_ms: None,
                    error_terminal: false,
                    missing_secrets: Vec::new(),
                    next_commands: Vec::new(),
                };
                let decoded_run: RunResult =
                    serde_json::from_str(&serde_json::to_string(&run).unwrap()).unwrap();
                prop_assert_eq!(decoded_run, run);

                let mut llm_req = base_llm_req("http://127.0.0.1:8080/v1".to_owned());
                llm_req.api_key = Some(SecretString::from(secret.clone()));
                llm_req.temperature = Some(temp);
                let req_json = serde_json::to_string(&llm_req).unwrap();
                prop_assert!(!req_json.contains(&secret));
                prop_assert!(!req_json.contains("api_key"));
                let decoded_req: LlmCompletionRequest = serde_json::from_str(&req_json).unwrap();
                prop_assert!(decoded_req.api_key.is_none());

                let llm_res = LlmCompletionResult {
                    schema_version: HEADLESS_SCHEMA_VERSION,
                    ok: true,
                    provider: "openai".to_owned(),
                    model: "gpt-6-luna".to_owned(),
                    message: CanonicalMessage::assistant_text(text.clone()),
                    text: text.clone(),
                    structured: Some(json!({"big": dur})),
                    reasoning: Some("r".to_owned()),
                    stop_reason: Some("tool_calls".to_owned()),
                    tool_calls: vec![LlmToolCall {
                        id: "c1".to_owned(),
                        name: "fn".to_owned(),
                        args: json!({"v": dur}),
                    }],
                    usage,
                    duration_ms: dur,
                };
                let decoded_llm_res: LlmCompletionResult =
                    serde_json::from_str(&serde_json::to_string(&llm_res).unwrap()).unwrap();
                prop_assert_eq!(decoded_llm_res, llm_res);
            }
        }
    }
}
