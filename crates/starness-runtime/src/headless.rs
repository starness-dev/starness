//! Versioned headless JSON contracts and programmatic API for external harnesses,
//! SDKs, and CI tooling (`check`, `run`, `llm`, and `eval`).
//!
//! All wire types in this module avoid `#[serde(flatten)]` and internally tagged enums
//! so deserialization remains safe with `serde_json/arbitrary_precision` enabled.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use starness_ir::{BudgetOverride, BuiltinService, CanonicalMessage, IrDiagnostic};
use starness_starlark::{
    ChartCompileError, CompiledArtifact, CompiledChart, compile_starlark_artifact_file,
    compile_starlark_artifact_file_with_source,
};

use crate::builtins::llm::execute_llm;
use crate::engine::MachineStatus;
use crate::exec_ctx::{ExecCtx, InvokeMeta};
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

    /// Converts a [`ChartCompileError`] into one or more spanned [`StructuredDiagnostic`]s.
    pub fn from_compile_error(fallback_file: &str, err: &ChartCompileError) -> Vec<Self> {
        if let Some((diagnostics, _sources)) = err.ir_diagnostics() {
            return diagnostics
                .iter()
                .map(|d| Self::from_ir_diagnostic(d, Some(fallback_file)))
                .collect();
        }

        let (code, raw_message, default_help) = match err {
            ChartCompileError::Io { path, source } => (
                "io-error",
                format!("failed to read `{path}`: {source}"),
                None,
            ),
            ChartCompileError::LoadCycle(module) => (
                "load-cycle",
                format!("cyclic `load()` dependency detected involving `{module}`"),
                Some("break the circular `load(...)` dependency between modules"),
            ),
            ChartCompileError::Parse(msg) => ("parse-error", msg.clone(), None),
            ChartCompileError::Typecheck(msg) => ("typecheck-error", msg.clone(), None),
            ChartCompileError::Eval(msg) => ("eval-error", msg.clone(), None),
            ChartCompileError::Freeze(msg) => ("freeze-error", msg.clone(), None),
            ChartCompileError::MissingExport { module, symbol } => (
                "missing-export",
                format!("module `{module}` does not export `{symbol}`"),
                Some("check the `--export` symbol name or define the variable at top level"),
            ),
            ChartCompileError::NoStateChartExport { module } => (
                "no-statechart-export",
                format!("module `{module}` does not export any `StateChart`"),
                Some("export a `statechart(...)` or `machine(...)` value at module scope"),
            ),
            ChartCompileError::AmbiguousExport { module, candidates } => (
                "ambiguous-export",
                format!(
                    "module `{module}` exports multiple `StateChart` values ({})",
                    candidates.join(", ")
                ),
                Some("pass `--export <name>` to select one export"),
            ),
            ChartCompileError::InvalidExportType {
                module,
                symbol,
                actual,
            } => (
                "invalid-export-type",
                format!("export `{symbol}` in `{module}` has type `{actual}`, expected `StateChart`"),
                None,
            ),
            ChartCompileError::NoTestSuiteExport { module } => (
                "no-test-suite-export",
                format!("module `{module}` does not export any `TestSuite`"),
                None,
            ),
            ChartCompileError::AmbiguousTestSuiteExport { module, candidates } => (
                "ambiguous-test-suite-export",
                format!(
                    "module `{module}` exports multiple `TestSuite` values ({})",
                    candidates.join(", ")
                ),
                Some("pass `--export <name>` to select one test suite"),
            ),
            ChartCompileError::NoEvalSuiteExport { module } => (
                "no-eval-suite-export",
                format!("module `{module}` does not export any `EvalSuite`"),
                None,
            ),
            ChartCompileError::AmbiguousEvalSuiteExport { module, candidates } => (
                "ambiguous-eval-suite-export",
                format!(
                    "module `{module}` exports multiple `EvalSuite` values ({})",
                    candidates.join(", ")
                ),
                Some("pass `--export <name>` to select one eval suite"),
            ),
            ChartCompileError::IrValidation { .. } => unreachable!("handled above"),
        };

        let blocks: Vec<&str> = raw_message
            .split("\n\n")
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .collect();

        if matches!(
            err,
            ChartCompileError::Parse(_) | ChartCompileError::Typecheck(_) | ChartCompileError::Eval(_)
        ) && blocks.len() > 1
        {
            return blocks
                .into_iter()
                .map(|block| parse_starlark_diagnostic_block(code, block, fallback_file, default_help))
                .collect();
        }

        vec![parse_starlark_diagnostic_block(
            code,
            &raw_message,
            fallback_file,
            default_help,
        )]
    }
}

fn parse_starlark_diagnostic_block(
    code: &str,
    raw: &str,
    fallback_file: &str,
    default_help: Option<&str>,
) -> StructuredDiagnostic {
    let location = extract_span_from_text(raw);
    let (file, line, column) = match location {
        Some((f, l, c)) => (Some(f), Some(l), Some(c)),
        None => (Some(fallback_file.to_owned()), None, None),
    };
    let message = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(raw)
        .to_owned();
    let help = raw
        .lines()
        .map(str::trim)
        .find_map(|l| {
            l.strip_prefix("= help:")
                .or_else(|| l.strip_prefix("help:"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .or_else(|| default_help.map(ToOwned::to_owned));

    StructuredDiagnostic {
        severity: "error".to_owned(),
        code: Some(code.to_owned()),
        message,
        file,
        line,
        column,
        help,
    }
}

fn extract_span_from_text(raw: &str) -> Option<(String, usize, usize)> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("-->").map(str::trim)
            && let Some(parsed) = parse_file_line_col(rest)
        {
            return Some(parsed);
        }
        if let Some(parsed) = parse_file_line_col(trimmed) {
            return Some(parsed);
        }
        if let Some(idx) = trimmed.find('(')
            && let Some(end) = trimmed[idx + 1..].find(')')
        {
            let inside = &trimmed[idx + 1..idx + 1 + end];
            if let Some(parsed) = parse_file_line_col(inside) {
                return Some(parsed);
            }
        }
    }
    None
}

fn parse_file_line_col(s: &str) -> Option<(String, usize, usize)> {
    let candidate = s.split_whitespace().next()?;
    let trimmed = candidate.trim_end_matches(':');
    let mut parts = trimmed.rsplitn(3, ':');
    let col_str = parts.next()?;
    let line_str = parts.next()?;
    let file_part = parts.next()?;
    if file_part.is_empty() {
        return None;
    }
    // Avoid matching URLs like `https://host:8080/path` or timestamps.
    if file_part.contains("://") {
        return None;
    }
    let line: usize = line_str.parse().ok()?;
    let col_clean: String = col_str.chars().take_while(char::is_ascii_digit).collect();
    let col: usize = col_clean.parse().ok()?;
    if line == 0 || col == 0 {
        return None;
    }
    Some((file_part.to_owned(), line, col))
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
    let (kind, machine_id) = match artifact {
        CompiledArtifact::Chart(c) => ("statechart", Some(c.ir.id)),
        CompiledArtifact::TestSuite(s) => ("test_suite", Some(s.chart.ir.id)),
        CompiledArtifact::EvalSuite(s) => ("eval_suite", Some(s.chart.ir.id)),
    };
    CheckFileReport {
        ok: true,
        file: file.to_owned(),
        kind: kind.to_owned(),
        machine_id,
        diagnostics: Vec::new(),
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
        }
    }
}

/// Counts `TraceEvent::Transition` records in a captured trace history.
pub fn count_transitions(records: &[TraceRecord]) -> usize {
    records
        .iter()
        .filter(|r| matches!(r.event, TraceEvent::Transition { .. }))
        .count()
}

/// Executes a compiled statechart headlessly (sync via [`StarnessSyncRunner`] or async via
/// [`StarnessActor`]) and returns a structured [`RunResult`].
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
            if let Value::Object(ctx_map) = &mut prepared.ir.context {
                for (k, v) in patch_map {
                    ctx_map.insert(k.clone(), v.clone());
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

    let uses_builtin_async = chart_uses_builtin_services(&prepared);
    let run_async = options.force_async || uses_builtin_async;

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
    let mut callbacks = options
        .callbacks
        .unwrap_or_default();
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

    let status_enum = if run_error.is_some() {
        MachineStatus::Error
    } else {
        runner.status()
    };
    let done = runner.is_done();
    let final_states = runner.active_states();
    let output = runner
        .resolved_output()
        .unwrap_or_else(|_| runner.output().clone());
    let context = runner.context().clone();
    let usage = runner.usage_report();
    let hub = runner.trace_hub();
    hub.close();
    let transitions = count_transitions(&hub.history());
    let ok = run_error.is_none() && status_enum != MachineStatus::Error;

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
    let mut run_error: Option<String> = None;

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
        if wait_until_quiescent_or_done(&actor, chart, timeout)
            .await
            .is_err()
        {
            run_error = Some(format!("execution timed out after {}s", timeout.as_secs()));
            break;
        }
    }

    if run_error.is_none()
        && !actor.is_done()
        && active_states_have_autonomous_work(&chart.ir, &actor.active_states())
    {
        match tokio::time::timeout(timeout, actor.wait_done()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => run_error = Some(err.to_string()),
            Err(_) => {
                run_error = Some(format!("execution timed out after {}s", timeout.as_secs()));
            }
        }
    }

    let view = actor.subscribe().borrow().clone();
    if run_error.is_none()
        && let Some(err) = view.error()
    {
        run_error = Some(err.to_owned());
    }

    let status_enum = if run_error.is_some() {
        MachineStatus::Error
    } else {
        view.status()
    };
    let done = actor.is_done();
    let final_states = actor.active_states();
    let output = actor
        .resolved_output()
        .await
        .unwrap_or_else(|_| actor.output());
    let context = actor.context().await.unwrap_or(Value::Null);
    let usage = actor.usage_report();
    actor.stop().await;
    let hub = actor.trace_hub();
    hub.close();
    let transitions = count_transitions(&hub.history());
    let ok = run_error.is_none() && status_enum != MachineStatus::Error;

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

fn chart_uses_builtin_services(chart: &CompiledChart) -> bool {
    fn walk(states: &indexmap::IndexMap<starness_ir::StateId, starness_ir::StateNodeDef>) -> bool {
        for node in states.values() {
            for inv in node.invoke() {
                if starness_starlark::is_builtin_service(inv.service_ref().display_label()) {
                    return true;
                }
            }
            if let Some(children) = node.children()
                && walk(children)
            {
                return true;
            }
        }
        false
    }
    walk(&chart.ir.states)
}

/// Request payload for [`complete_llm_headless`], executing `@starness/llm` directly
/// without temporary `.star` files or subprocesses.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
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
    pub tool_choice: Option<Value>,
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
        if let Some(key) = &self.api_key {
            model_map.insert("api_key".to_owned(), Value::String(key.clone()));
        }
        if let Some(temp) = self.temperature {
            model_map.insert("temperature".to_owned(), serde_json::json!(temp));
        }
        if let Some(max_tok) = self.max_tokens {
            model_map.insert("max_tokens".to_owned(), serde_json::json!(max_tok));
        }
        if let Some(top_p) = self.top_p {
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
            input.insert("tool_choice".to_owned(), tc.clone());
        }
        Ok(Value::Object(input))
    }
}

/// Versioned structured result returned by [`complete_llm_headless`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmCompletionResult {
    pub schema_version: u32,
    pub ok: bool,
    pub model: String,
    pub message: CanonicalMessage,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    pub usage: UsageReport,
    pub duration_ms: u64,
}

/// Invokes the built-in `@starness/llm` driver directly via [`ExecCtx`] without creating
/// temporary `.star` files or spawning subprocesses.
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

    let out = execute_llm(&exec, Value::Null, driver_input).await?;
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
    let message: CanonicalMessage = serde_json::from_value(
        out.get("message")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("`@starness/llm` response missing `message`"))?,
    )
    .context("failed deserializing canonical assistant message from `@starness/llm`")?;
    let structured = out.get("structured").filter(|v| !v.is_null()).cloned();
    let usage = hub.usage_report();
    hub.close();

    Ok(LlmCompletionResult {
        schema_version: HEADLESS_SCHEMA_VERSION,
        ok: true,
        model,
        message,
        text,
        structured,
        usage,
        duration_ms: duration_ms_u64(started.elapsed()),
    })
}

fn duration_ms_u64(elapsed: Duration) -> u64 {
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
}
