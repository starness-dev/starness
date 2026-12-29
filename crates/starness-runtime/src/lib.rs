//! Executes [`CompiledChart`] directly via the owned Harel statechart [`engine`],
//! bridging pure frozen Starlark guards, delays & reducers with effectful Rust host callbacks.

pub mod atif;
pub mod blob_store;
pub mod builtins;
pub mod driver;
pub mod engine;
pub mod eval;
pub mod exec_ctx;
pub mod headless;
pub mod mcp_auth;
pub mod mcp_server;
pub mod pricing;
pub mod scxml;
pub mod serve;
pub mod serve_auth;
pub mod store;
pub mod testing;
pub mod timer_scheduler;
pub mod trace;
pub mod usage;

pub use atif::{
    ATIF_SCHEMA_VERSION, AtifAgent, AtifExportMeta, AtifFinalMetrics, AtifObservation,
    AtifObservationResult, AtifStep, AtifStepMetrics, AtifToolCall, AtifTrajectory,
    trace_records_to_atif,
};
pub use eval::{
    EvalCaseSummary, EvalComparison, EvalRunOptions, EvalSuiteReport, EvalTrialReport,
    GraderOutcome, StructuredToolError, compare_eval_reports, resolve_eval_cases, run_eval_suite,
};
pub use headless::{
    CheckFileReport, CheckSuiteReport, HEADLESS_SCHEMA_VERSION, HeadlessRunOptions,
    LlmCompletionRequest, LlmCompletionResult, LlmToolCall, RunEventInput, RunResult,
    StructuredDiagnostic, check_file, check_source, complete_llm_headless, count_transitions,
    duration_ms_u64, run_chart_headless, validate_chart_models,
};

pub use testing::{
    InvocationRequest, RecordedInvocation, ScenarioAbort, ScenarioReport, StubInvoker,
    TestSuiteReport, run_scenario, run_test_suite,
};

pub use mcp_auth::{
    KeychainCredentialStore, McpOAuthLoginSummary, mcp_oauth_login, mcp_oauth_logout,
    mcp_oauth_status, normalize_mcp_url,
};

pub use mcp_server::{
    McpInstanceView, McpMachineBackend, McpMachineEntry, McpServerOptions, StarnessMcpHandler,
    build_stateless_http_mcp_service, serve_chart_as_mcp_io, serve_chart_as_mcp_stdio,
};

pub use pricing::{
    DecisionModelCheck, DriverFamily, LlmModelCheck, ModelCatalogRow, ModelListFilter,
    PricingService, PricingStatus, ResolvedCost,
};
pub use scxml::to_scxml;
pub use engine::{
    ActorView, EngineClock, EngineLifecycle, EngineSnapshot, FatalAbort, MachineStatus, RealClock,
    SimulatedClock, StopReason, TimerDeadline, earliest_wall_epoch_ms,
};
pub use timer_scheduler::{
    CloudTimerScheduler, InMemoryTimerScheduler, NoopTimerScheduler, TIMER_CALLBACK_TOKEN_ENV,
    TIMER_CALLBACK_URL_ENV, TimerScheduler, TimerSchedulerEvent,
};
pub use builtins::secrets::{
    ChartSecretStatus, collect_secret_statuses, is_ai_gateway_configured,
    preflight_check_chart_secrets,
};
pub use serve::{
    CommandKeepAwake, KEEP_AWAKE_ACQUIRE_ARGS_ENV, KEEP_AWAKE_CMD_ENV,
    KEEP_AWAKE_RELEASE_ARGS_ENV, KeepAwakeHook, NoopKeepAwake, PersistedChartState,
    ServeDefinition, ServeOptions, bind_serve_listener, record_compound_history,
    render_instance_agent_markdown, render_machine_agent_markdown, serve_charts_http,
};
pub use serve_auth::{
    AuthAction, AuthError, AuthIdentity, AuthRequest, BearerTokenAuthenticator,
    DEFAULT_SERVE_AUTH_HEADER, SERVE_AUTH_HEADER_ENV, ServeAuthenticator, is_loopback_bind_addr,
};
pub use blob_store::{
    BlobRef, ObjectBlobStore, StoredBlobMeta, default_blob_root_for_db, sanitize_upload_filename,
    sha256_hex,
};
pub use object_store::{self, ObjectStore};
pub use store::{InstanceSnapshot, InstanceStatus, InstanceStore, PurgeOutcome, SqliteStore};
pub use driver::{BuiltinEffectDriver, EffectDriver, EffectFuture};
pub use exec_ctx::{ExecCtx, InvokeMeta, StateChartRuntimeScope, ToolRuntimeScope};
pub use trace::{ProgressKind, TraceEvent, TraceEventInfo, TraceHub, TraceReceiver, TraceRecord};
pub use usage::{
    BudgetCheckOutcome, BudgetViolation, BudgetViolationKind, UsageRecord, UsageReport,
    UsageSample, UsageSnapshot, UsageTracker, format_count, format_usage_summary, format_usd,
};

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Map, Value};
use starness_ir::{
    ActionDef, AssignRef, CallableId, DelayRef, EffectSpec, FinalOutput, GuardRef, InvokeDef,
    MachineDef, OutcomeDef, StateId, StateKind, StateNodeDef, StatePath, TransitionDef,
    TransitionKind, ValueExpr,
};
use starness_starlark::{CallableArity, CompiledCallable, CompiledChart};
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::values::dict::AllocDict;
use starlark::values::list::AllocList;
use starlark::values::{Heap, OwnedFrozenValue, Value as StarlarkVal};
use thiserror::Error;

/// Errors produced during machine compilation or runtime execution.
#[derive(Debug, Error)]
pub enum ChartRuntimeError {
    #[error("failed to compile statechart into runtime engine: {0}")]
    EngineCompile(String),

    #[error("runtime execution error: {0}")]
    Execution(String),
}

/// Event view passed to Rust host callbacks.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartEvent {
    pub event_type: String,
    pub payload: Value,
}

type SyncActionHandler =
    Arc<dyn Fn(&mut Value, &ChartEvent) -> anyhow::Result<()> + Send + Sync + 'static>;
type SyncGuardHandler =
    Arc<dyn Fn(&Value, &ChartEvent) -> anyhow::Result<bool> + Send + Sync + 'static>;
type SyncServiceHandler =
    Arc<dyn Fn(&ExecCtx, &Value, &Value) -> anyhow::Result<Value> + Send + Sync + 'static>;
type SyncDelayHandler =
    Arc<dyn Fn(&Value, &ChartEvent) -> anyhow::Result<f64> + Send + Sync + 'static>;
type AsyncServiceHandler = Arc<
    dyn Fn(ExecCtx, Value, Value) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// Builder for registering effectful Rust actions, invoked services, delays, and named host guards.
#[derive(Clone, Default)]
pub struct HostCallbacks {
    actions: HashMap<String, SyncActionHandler>,
    guards: HashMap<String, SyncGuardHandler>,
    fixed_delays: HashMap<String, f64>,
    dynamic_delays: HashMap<String, SyncDelayHandler>,
    sync_services: HashMap<String, SyncServiceHandler>,
    async_services: HashMap<String, AsyncServiceHandler>,
    effect_driver: Option<Arc<dyn EffectDriver>>,
    strict_actions: bool,
    budget_override: Option<starness_ir::BudgetOverride>,
    blob_store: Option<Arc<crate::blob_store::ObjectBlobStore>>,
}

impl std::fmt::Debug for HostCallbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostCallbacks")
            .field("actions", &self.actions.keys().collect::<Vec<_>>())
            .field("guards", &self.guards.keys().collect::<Vec<_>>())
            .field(
                "fixed_delays",
                &self.fixed_delays.keys().collect::<Vec<_>>(),
            )
            .field(
                "dynamic_delays",
                &self.dynamic_delays.keys().collect::<Vec<_>>(),
            )
            .field(
                "sync_services",
                &self.sync_services.keys().collect::<Vec<_>>(),
            )
            .field(
                "async_services",
                &self.async_services.keys().collect::<Vec<_>>(),
            )
            .field("has_effect_driver", &self.effect_driver.is_some())
            .field("strict_actions", &self.strict_actions)
            .finish()
    }
}

impl HostCallbacks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches a partial host/CLI [`BudgetOverride`](starness_ir::BudgetOverride) that merges
    /// strictly with any `budget(...)` declared on the statechart.
    pub fn with_budget_override(mut self, ov: starness_ir::BudgetOverride) -> Self {
        if !ov.is_empty() {
            self.budget_override = Some(match &self.budget_override {
                Some(existing) => existing.merge_stricter(&ov),
                None => ov,
            });
        }
        self
    }

    /// Attaches an [`ObjectBlobStore`](crate::blob_store::ObjectBlobStore) so hosted instances
    /// can resolve `BlobRef.blob_id` attachments inside `@starness/llm`.
    pub fn with_blob_store(mut self, store: Arc<crate::blob_store::ObjectBlobStore>) -> Self {
        self.blob_store = Some(store);
        self
    }

    /// Returns the attached [`ObjectBlobStore`](crate::blob_store::ObjectBlobStore), if any.
    pub fn blob_store(&self) -> Option<&Arc<crate::blob_store::ObjectBlobStore>> {
        self.blob_store.as_ref()
    }

    /// Creates a `HostCallbacks` preloaded with all built-in `@starness/*` runtime drivers
    /// (`@starness/http`, `@starness/exec`, `@starness/acp`).
    #[must_use]
    pub fn with_builtins() -> Self {
        builtins::register_builtin_drivers(Self::default())
    }

    /// Registers all built-in `@starness/*` runtime drivers onto an existing `HostCallbacks`.
    #[must_use]
    pub fn register_builtins(self) -> Self {
        builtins::register_builtin_drivers(self)
    }

    /// Require every action declared in the Starlark statechart to have an explicit Rust handler.
    /// Defaults to `false` (unregistered actions default to no-ops).
    #[must_use]
    pub fn strict_actions(mut self, strict: bool) -> Self {
        self.strict_actions = strict;
        self
    }

    /// Registers a synchronous Rust action handler invoked by action name (e.g. `"CHARGE_CARD"`).
    #[must_use]
    pub fn on_action<F>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(&mut Value, &ChartEvent) -> anyhow::Result<()> + Send + Sync + 'static,
    {
        self.actions.insert(name.into(), Arc::new(handler));
        self
    }

    /// Registers a named Rust host guard predicate (e.g. `"IS_AUTHORIZED"`).
    #[must_use]
    pub fn on_guard<F>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(&Value, &ChartEvent) -> anyhow::Result<bool> + Send + Sync + 'static,
    {
        self.guards.insert(name.into(), Arc::new(handler));
        self
    }

    /// Registers a named fixed delay in milliseconds (referenced in Starlark via `after(delay = "NAME", ...)`).
    #[must_use]
    pub fn on_delay_ms(mut self, name: impl Into<String>, ms: f64) -> Self {
        self.fixed_delays.insert(name.into(), ms);
        self
    }

    /// Registers a named dynamic Rust delay `(ctx, event) -> Result<f64>` in milliseconds.
    #[must_use]
    pub fn on_delay_fn<F>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(&Value, &ChartEvent) -> anyhow::Result<f64> + Send + Sync + 'static,
    {
        self.dynamic_delays.insert(name.into(), Arc::new(handler));
        self
    }

    /// Attaches a typed [`EffectDriver`] for built-in `@starness/*` services.
    #[must_use]
    pub fn with_effect_driver<D: EffectDriver>(mut self, driver: D) -> Self {
        self.effect_driver = Some(Arc::new(driver));
        self
    }

    /// Attaches a shared typed [`EffectDriver`] for built-in `@starness/*` services.
    #[must_use]
    pub fn with_effect_driver_arc(mut self, driver: Arc<dyn EffectDriver>) -> Self {
        self.effect_driver = Some(driver);
        self
    }

    /// Registers a synchronous service `(exec, ctx, input) -> Result<Value>` usable in both
    /// [`ChartSyncRunner`] and [`ChartActor`] via Starlark `invoke(src = ...)`.
    #[must_use]
    pub fn on_sync_service<F>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(&ExecCtx, &Value, &Value) -> anyhow::Result<Value> + Send + Sync + 'static,
    {
        self.sync_services.insert(name.into(), Arc::new(handler));
        self
    }

    /// Registers an asynchronous Tokio service `(exec, ctx, input) -> Future<Result<Value>>`
    /// invoked via Starlark `invoke(src = ...)` and cancelled automatically if the state exits.
    #[must_use]
    pub fn on_async_service<F, Fut>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(ExecCtx, Value, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
    {
        self.async_services.insert(
            name.into(),
            Arc::new(move |exec, ctx, inp| Box::pin(handler(exec, ctx, inp))),
        );
        self
    }

    /// Returns `true` when an async service handler is registered under `name`.
    pub fn has_async_service(&self, name: &str) -> bool {
        self.async_services.contains_key(name)
    }

    /// Dispatches a `@starness/llm` invocation honoring custom `on_async_service` overrides and
    /// attached [`EffectDriver`]s before falling back to [`builtins::llm::execute_llm`].
    pub(crate) async fn dispatch_llm(
        &self,
        exec: &ExecCtx,
        input: Value,
    ) -> anyhow::Result<Value> {
        let llm_src = starness_ir::BuiltinService::Llm.service_name();
        if let Some(handler) = self.async_services.get(llm_src) {
            return handler(exec.clone(), Value::Null, input).await;
        }
        if let Some(driver) = &self.effect_driver {
            return driver
                .execute_async(starness_ir::BuiltinService::Llm, exec.clone(), Value::Null, input)
                .await;
        }
        builtins::llm::execute_llm(exec, Value::Null, input).await
    }

    /// Returns a copy without `budget_override` (used when forwarding callbacks to child statecharts).
    pub(crate) fn without_budget_override(mut self) -> Self {
        self.budget_override = None;
        self
    }
}

fn validate_ir_for_runtime(ir: &MachineDef) -> Result<(), ChartRuntimeError> {
    ir.validate().map_err(|errs| {
        let summary = errs
            .into_iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        ChartRuntimeError::EngineCompile(summary)
    })
}

/// Renders a clean Harel `stateDiagram-v2` Mermaid diagram from a [`CompiledChart`].
pub fn render_mermaid(chart: &CompiledChart) -> Result<String, ChartRuntimeError> {
    validate_ir_for_runtime(&chart.ir)?;
    Ok(render_harel_mermaid(&chart.ir, &chart.callables))
}

/// Renders a Harel `stateDiagram-v2` Mermaid diagram directly from [`MachineDef`].
pub fn render_ir_mermaid(ir: &MachineDef) -> Result<String, ChartRuntimeError> {
    validate_ir_for_runtime(ir)?;
    Ok(render_harel_mermaid(ir, &[]))
}

const MERMAID_KEYWORDS: &[&str] = &[
    "state",
    "end",
    "note",
    "direction",
    "class",
    "classDef",
    "style",
    "click",
    "default",
    "scale",
    "hide",
];

fn callable_label(callables: &[CompiledCallable], slot: CallableId, fallback: String) -> String {
    callables
        .get(slot.0)
        .map(|c| c.name.clone())
        .unwrap_or(fallback)
}

fn mermaid_safe_id(raw: &str) -> String {
    let is_ident = !raw.is_empty()
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    if is_ident && !MERMAID_KEYWORDS.contains(&raw) {
        raw.to_owned()
    } else {
        let sanitized: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!("s_{sanitized}")
    }
}

fn format_guard_label(guard: &GuardRef, callables: &[CompiledCallable]) -> String {
    match guard {
        GuardRef::Named(name) => name.clone(),
        GuardRef::StarlarkSlot(slot) => {
            callable_label(callables, *slot, GuardRef::starlark_slot_name(*slot))
        }
        GuardRef::StateIn(state_id) => format!("in {state_id}"),
        GuardRef::ChildFinalState(state_id) => format!("final_state == {state_id}"),
        GuardRef::AllOf(items) => items
            .iter()
            .map(|g| format_guard_label(g, callables))
            .collect::<Vec<_>>()
            .join(" && "),
        GuardRef::AnyOf(items) => items
            .iter()
            .map(|g| format_guard_label(g, callables))
            .collect::<Vec<_>>()
            .join(" || "),
        GuardRef::Not(inner) => format!("!{}", format_guard_label(inner, callables)),
    }
}

fn format_transition_label(tr: &TransitionDef, callables: &[CompiledCallable]) -> String {
    let mut label = tr.event.replace([';', '\n'], " ");

    if let Some(guard) = tr.guard() {
        let g = format_guard_label(guard, callables);
        label.push_str(&format!(" [{g}]"));
    }

    let mut effects: Vec<String> = Vec::new();
    if let Some(assign) = tr.assign() {
        let fn_name = match assign {
            AssignRef::StarlarkSlot(slot) => {
                callable_label(callables, *slot, AssignRef::starlark_slot_name(*slot))
            }
        };
        effects.push(format!("assign {fn_name}"));
    }
    effects.extend(tr.actions().iter().map(ActionDef::diagram_label));

    if !effects.is_empty() {
        label.push_str(" / ");
        label.push_str(&effects.join(", "));
    }

    label
}

fn render_harel_mermaid(ir: &MachineDef, callables: &[CompiledCallable]) -> String {
    let mut lines = vec![
        "stateDiagram-v2".to_owned(),
        format!("    [*] --> {}", mermaid_safe_id(ir.initial.as_str())),
    ];
    let mut edges = Vec::new();

    for (state_id, node) in &ir.states {
        emit_mermaid_node(state_id, node, 1, callables, &mut lines, &mut edges);
    }

    if !edges.is_empty() {
        lines.push(String::new());
        lines.extend(edges);
    }

    lines.join("\n")
}

fn emit_mermaid_node(
    state_id: &StateId,
    node: &StateNodeDef,
    depth: usize,
    callables: &[CompiledCallable],
    lines: &mut Vec<String>,
    edges: &mut Vec<String>,
) {
    let pad = "    ".repeat(depth);
    let mid = mermaid_safe_id(state_id.as_str());

    if let StateKind::History {
        deep,
        default_target,
    } = &node.kind
    {
        let hist_symbol = if *deep { "H*" } else { "H" };
        lines.push(format!("{pad}state \"{hist_symbol}\" as {mid}"));
        if let Some(target) = default_target {
            edges.push(format!(
                "    {mid} --> {} : default",
                mermaid_safe_id(target.as_str())
            ));
        }
        return;
    }

    if mid != state_id.as_str() {
        let escaped = state_id.as_str().replace('"', "#quot;");
        lines.push(format!("{pad}state \"{escaped}\" as {mid}"));
    }

    match &node.kind {
        StateKind::Compound {
            initial, states, ..
        } => {
            if mid == state_id.as_str() {
                lines.push(format!("{pad}state {mid} {{"));
            } else {
                lines.pop();
                let escaped = state_id.as_str().replace('"', "#quot;");
                lines.push(format!("{pad}state \"{escaped}\" as {mid} {{"));
            }
            let inner_pad = "    ".repeat(depth + 1);
            lines.push(format!(
                "{inner_pad}[*] --> {}",
                mermaid_safe_id(initial.as_str())
            ));
            for (child_id, child_node) in states {
                emit_mermaid_node(
                    child_id,
                    child_node,
                    depth + 1,
                    callables,
                    lines,
                    edges,
                );
            }
            lines.push(format!("{pad}}}"));
        }
        StateKind::Parallel { states, .. } => {
            if mid == state_id.as_str() {
                lines.push(format!("{pad}state {mid} {{"));
            } else {
                lines.pop();
                let escaped = state_id.as_str().replace('"', "#quot;");
                lines.push(format!("{pad}state \"{escaped}\" as {mid} {{"));
            }
            let inner_pad = "    ".repeat(depth + 1);
            for (idx, (region_id, region_node)) in states.iter().enumerate() {
                if idx > 0 {
                    lines.push(format!("{inner_pad}--"));
                }
                lines.push(format!(
                    "{inner_pad}[*] --> {}",
                    mermaid_safe_id(region_id.as_str())
                ));
                emit_mermaid_node(
                    region_id,
                    region_node,
                    depth + 1,
                    callables,
                    lines,
                    edges,
                );
            }
            lines.push(format!("{pad}}}"));
        }
        StateKind::Atomic(_) | StateKind::Final { .. } | StateKind::History { .. } => {}
    }

    if !node.tags.is_empty() {
        lines.push(format!("{pad}{mid} : tags [{}]", node.tags.join(", ")));
    }
    if !node.entry().is_empty() {
        let entry_labels: Vec<String> = node.entry().iter().map(ActionDef::diagram_label).collect();
        lines.push(format!("{pad}{mid} : entry / {}", entry_labels.join(", ")));
    }
    if !node.exit().is_empty() {
        let exit_labels: Vec<String> = node.exit().iter().map(ActionDef::diagram_label).collect();
        lines.push(format!("{pad}{mid} : exit / {}", exit_labels.join(", ")));
    }

    for inv in node.invoke() {
        let inv_name = format_invoke_id_label(inv);
        let inv_display = format_invoke_src_label(inv);
        lines.push(format!("{pad}{mid} : invoke / {inv_display}"));

        for outcome in &inv.on_done {
            emit_outcome_mermaid(
                &mid,
                &pad,
                &format!("done.invoke.{inv_name}"),
                outcome,
                callables,
                lines,
                edges,
            );
        }

        for outcome in &inv.on_error {
            emit_outcome_mermaid(
                &mid,
                &pad,
                &format!("error.invoke.{inv_name}"),
                outcome,
                callables,
                lines,
                edges,
            );
        }
    }

    for outcome in node.on_done() {
        emit_outcome_mermaid(&mid, &pad, "onDone", outcome, callables, lines, edges);
    }

    for outcome in node.always() {
        emit_outcome_mermaid(&mid, &pad, "always", outcome, callables, lines, edges);
    }

    for after_def in node.after() {
        let delay_display = match &after_def.delay {
            DelayRef::FixedMs(ms) => format!("{ms}ms"),
            DelayRef::Named(name) => name.clone(),
            DelayRef::StarlarkSlot(slot) => {
                callable_label(callables, *slot, DelayRef::starlark_slot_name(*slot))
            }
        };
        for outcome in &after_def.outcomes {
            emit_outcome_mermaid(
                &mid,
                &pad,
                &format!("after {delay_display}"),
                outcome,
                callables,
                lines,
                edges,
            );
        }
    }

    for tr in node.on() {
        match &tr.kind {
            TransitionKind::Forbid => {
                lines.push(format!("{pad}{mid} : forbid {}", tr.event));
            }
            TransitionKind::Transition { targets, .. } => {
                let label = format_transition_label(tr, callables);
                if targets.is_empty() {
                    lines.push(format!("{pad}{mid} : internal {label}"));
                } else {
                    for t in targets {
                        edges.push(format!(
                            "    {mid} --> {} : {label}",
                            mermaid_safe_id(t.as_str())
                        ));
                    }
                }
            }
        }
    }

    if matches!(node.kind, StateKind::Final { .. }) {
        edges.push(format!("    {mid} --> [*]"));
    }
}

fn format_invoke_id_label(inv: &InvokeDef) -> String {
    inv.id
        .clone()
        .unwrap_or_else(|| inv.service_ref().display_label().to_owned())
}

fn format_invoke_src_label(inv: &InvokeDef) -> String {
    match &inv.effect {
        EffectSpec::Http { request } => {
            if request.as_literal().is_some_and(Value::is_object) || matches!(request, ValueExpr::Object(_)) {
                let m = request
                    .get_literal_field("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET");
                let u = request
                    .get_literal_field("url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !u.is_empty() || request.get_literal_field("method").is_some() {
                    return format!("http {m} {u}").trim().to_owned();
                }
            }
            "http".to_owned()
        }
        EffectSpec::Exec { spec } => {
            if let Some(cmd) = spec
                .get_literal_field("cmd")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
            {
                return format!("exec {cmd}");
            }
            "exec".to_owned()
        }
        EffectSpec::Acp { agent, .. } => {
            if agent.as_literal().is_some_and(Value::is_object) || matches!(agent, ValueExpr::Object(_)) {
                let id = agent
                    .get_literal_field("id")
                    .and_then(Value::as_str)
                    .unwrap_or("agent");
                let cmd = agent
                    .get_literal_field("command")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return format!("acp {id} ({cmd})").trim().to_owned();
            }
            "acp".to_owned()
        }
        EffectSpec::Mcp { server, tool, .. } => {
            let sid = server
                .get_literal_field("id")
                .and_then(Value::as_str)
                .unwrap_or("mcp");
            let tool_name = tool
                .as_literal()
                .and_then(Value::as_str)
                .unwrap_or("call");
            format!("mcp {sid}.{tool_name}")
        }
        EffectSpec::Decide { provider, .. } => {
            if provider.as_literal().is_some_and(Value::is_object)
                || matches!(provider, ValueExpr::Object(_))
            {
                let p = provider
                    .get_literal_field("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("decide");
                let m = provider
                    .get_literal_field("model")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !m.is_empty() {
                    return format!("decide {p} ({m})");
                }
                return format!("decide {p}");
            }
            "decide".to_owned()
        }
        EffectSpec::Llm { model, .. } => {
            if let Some(m) = model
                .as_literal()
                .and_then(Value::as_str)
                .or_else(|| model.get_literal_field("model").and_then(Value::as_str))
                && !m.is_empty()
            {
                return format!("llm {}", m.replace("::", "/"));
            }
            "llm".to_owned()
        }
        EffectSpec::Batch { .. } => "batch".to_owned(),
        EffectSpec::Statechart { chart_id, .. } => {
            if !chart_id.is_empty() {
                format!("statechart:{chart_id}")
            } else {
                "statechart".to_owned()
            }
        }
        EffectSpec::Clock { .. } => "clock".to_owned(),
        EffectSpec::Custom { service, .. } => service.clone(),
    }
}

fn emit_outcome_mermaid(
    mid: &str,
    pad: &str,
    trigger_label: &str,
    outcome: &OutcomeDef,
    callables: &[CompiledCallable],
    lines: &mut Vec<String>,
    edges: &mut Vec<String>,
) {
    let synthetic = TransitionDef {
        event: trigger_label.to_owned(),
        kind: TransitionKind::Transition {
            targets: outcome.targets.clone(),
            guard: outcome.guard.clone(),
            actions: outcome.actions.clone(),
            assign: outcome.assign.clone(),
            reenter: outcome.reenter,
        },
        description: outcome.description.clone(),
        span: outcome.span.clone(),
    };
    let label = format_transition_label(&synthetic, callables);
    let all_targets = outcome.all_targets();
    if all_targets.is_empty() {
        lines.push(format!("{pad}{mid} : internal {label}"));
    } else {
        for target in all_targets {
            edges.push(format!(
                "    {mid} --> {} : {label}",
                mermaid_safe_id(target.as_str())
            ));
        }
    }
}

fn push_named_actions(actions: &[ActionDef], out: &mut HashSet<String>) {
    for act in actions {
        if let ActionDef::Named(name) = act {
            out.insert(name.clone());
        }
    }
}

pub(crate) fn collect_declared_named_actions(
    states: &IndexMap<StateId, StateNodeDef>,
    out: &mut HashSet<String>,
) {
    for node in states.values() {
        push_named_actions(node.entry(), out);
        push_named_actions(node.exit(), out);
        for tr in node.on() {
            push_named_actions(tr.actions(), out);
        }
        for outcome in node.always().iter().chain(node.on_done().iter()) {
            push_named_actions(&outcome.actions, out);
        }
        for after_def in node.after() {
            for outcome in &after_def.outcomes {
                push_named_actions(&outcome.actions, out);
            }
        }
        for inv in node.invoke() {
            for outcome in inv.on_done.iter().chain(inv.on_error.iter()) {
                push_named_actions(&outcome.actions, out);
            }
        }
        if let Some(children) = node.children() {
            collect_declared_named_actions(children, out);
        }
    }
}

pub(crate) fn eval_starlark_guard(
    guard_name: &str,
    guard_fn: &OwnedFrozenValue,
    record_ctor: Option<&OwnedFrozenValue>,
    type_registry: &starness_starlark::TypeRegistry,
    ctx: &Value,
    _event_type: &str,
    event_json: &Value,
) -> Result<bool, ChartRuntimeError> {
    starness_starlark::with_active_type_registry(type_registry, || {
        Module::with_temp_heap(|module| {
            let ctx_val = alloc_context_on_heap(&module, record_ctor, Some(type_registry), ctx)
                .map_err(|e| ChartRuntimeError::Execution(format!("guard `{guard_name}`: {e}")))?;
            let event_val = json_to_starlark_value(event_json, module.heap());

            // SAFETY: `module.frozen_heap()` retains a reference to `guard_fn.owner()` for `'v`.
            let callable_val =
                unsafe { guard_fn.owned_frozen_value(module.frozen_heap()) }.to_value();

            let mut eval = Evaluator::new(&module);
            let result = eval
                .eval_function(callable_val, &[ctx_val, event_val], &[])
                .map_err(|e| ChartRuntimeError::Execution(format!("guard `{guard_name}`: {e:#}")))?;

            result.unpack_bool().ok_or_else(|| {
                ChartRuntimeError::Execution(format!(
                    "guard `{guard_name}` returned `{}`, expected `bool`",
                    result.get_type()
                ))
            })
        })
    })
}

pub(crate) fn eval_starlark_reducer(
    reducer_name: &str,
    reducer_fn: &OwnedFrozenValue,
    record_ctor: Option<&OwnedFrozenValue>,
    type_registry: &starness_starlark::TypeRegistry,
    ctx: &Value,
    _event_type: &str,
    event_json: &Value,
) -> Result<Value, ChartRuntimeError> {
    starness_starlark::with_active_type_registry(type_registry, || {
        Module::with_temp_heap(|module| {
            let ctx_val = alloc_context_on_heap(&module, record_ctor, Some(type_registry), ctx)
                .map_err(|e| ChartRuntimeError::Execution(format!("reducer `{reducer_name}`: {e}")))?;
            let event_val = json_to_starlark_value(event_json, module.heap());

            // SAFETY: `module.frozen_heap()` retains a reference to `reducer_fn.owner()` for `'v`.
            let callable_val =
                unsafe { reducer_fn.owned_frozen_value(module.frozen_heap()) }.to_value();

            let mut eval = Evaluator::new(&module);
            let result = eval
                .eval_function(callable_val, &[ctx_val, event_val], &[])
                .map_err(|e| {
                    ChartRuntimeError::Execution(format!("reducer `{reducer_name}`: {e:#}"))
                })?;

            let next_json = starness_starlark::value_to_plain_json(result, "context").map_err(|e| {
                ChartRuntimeError::Execution(format!("assign reducer `{reducer_name}`: {e:#}"))
            })?;

            if !next_json.is_object() {
                return Err(ChartRuntimeError::Execution(format!(
                    "assign reducer `{reducer_name}` must return a dict or record, got `{}`",
                    result.get_type()
                )));
            }

            Ok(next_json)
        })
    })
}

pub(crate) fn eval_starlark_emit_payload(
    callable: &CompiledCallable,
    record_ctor: Option<&OwnedFrozenValue>,
    type_registry: &starness_starlark::TypeRegistry,
    ctx: &Value,
    _event_type: &str,
    event_json: &Value,
) -> Result<Value, ChartRuntimeError> {
    let label = &callable.name;
    starness_starlark::with_active_type_registry(type_registry, || {
        Module::with_temp_heap(|module| {
            let ctx_val = alloc_context_on_heap(&module, record_ctor, Some(type_registry), ctx)
                .map_err(|e| ChartRuntimeError::Execution(format!("emit_event `{label}`: {e}")))?;
            let event_val = json_to_starlark_value(event_json, module.heap());

            // SAFETY: `module.frozen_heap()` retains a reference to `callable.func.owner()` for `'v`.
            let callable_val =
                unsafe { callable.func.owned_frozen_value(module.frozen_heap()) }.to_value();

            let mut eval = Evaluator::new(&module);
            let result = match callable.arity {
                CallableArity::One => eval.eval_function(callable_val, &[ctx_val], &[]),
                CallableArity::Two | CallableArity::OneOrTwo => {
                    eval.eval_function(callable_val, &[ctx_val, event_val], &[])
                }
            }
            .map_err(|e| ChartRuntimeError::Execution(format!("emit_event `{label}`: {e:#}")))?;

            starness_starlark::value_to_plain_json(result, "emit_event.payload").map_err(|e| {
                ChartRuntimeError::Execution(format!(
                    "emit_event `{label}` payload rejected: {e:#}"
                ))
            })
        })
    })
}

pub(crate) fn eval_starlark_delay(
    delay_name: &str,
    delay_fn: &OwnedFrozenValue,
    record_ctor: Option<&OwnedFrozenValue>,
    type_registry: &starness_starlark::TypeRegistry,
    ctx: &Value,
    _event_type: &str,
    event_json: &Value,
) -> Result<f64, ChartRuntimeError> {
    starness_starlark::with_active_type_registry(type_registry, || {
        Module::with_temp_heap(|module| {
            let ctx_val = alloc_context_on_heap(&module, record_ctor, Some(type_registry), ctx)
                .map_err(|e| ChartRuntimeError::Execution(format!("delay `{delay_name}`: {e}")))?;
            let event_val = json_to_starlark_value(event_json, module.heap());

            // SAFETY: `module.frozen_heap()` retains a reference to `delay_fn.owner()` for `'v`.
            let callable_val =
                unsafe { delay_fn.owned_frozen_value(module.frozen_heap()) }.to_value();

            let mut eval = Evaluator::new(&module);
            let result = eval
                .eval_function(callable_val, &[ctx_val, event_val], &[])
                .map_err(|e| ChartRuntimeError::Execution(format!("delay `{delay_name}`: {e:#}")))?;

            let json_num = result.to_json_value().map_err(|e| {
                ChartRuntimeError::Execution(format!("delay `{delay_name}`: {e:#}"))
            })?;
            let ms = json_num.as_f64().ok_or_else(|| {
                ChartRuntimeError::Execution(format!(
                    "delay `{delay_name}` returned `{}`, expected non-negative int/float ms",
                    result.get_type()
                ))
            })?;
            if !ms.is_finite() || ms < 0.0 {
                return Err(ChartRuntimeError::Execution(format!(
                    "delay `{delay_name}` must return finite ms >= 0, got {ms}"
                )));
            }
            Ok(ms)
        })
    })
}

pub(crate) fn eval_value_expr(
    service_name: &str,
    expr: &ValueExpr,
    callables: &[CompiledCallable],
    record_ctor: Option<&OwnedFrozenValue>,
    type_registry: &starness_starlark::TypeRegistry,
    ctx: &Value,
) -> Result<Value, ChartRuntimeError> {
    match expr {
        ValueExpr::Literal(val) => Ok(val.clone()),
        ValueExpr::Callable(id) => {
            let callable = callables.get(id.0).ok_or_else(|| {
                ChartRuntimeError::Execution(format!(
                    "service `{service_name}` missing callable slot `{id}`"
                ))
            })?;
            eval_starlark_input_fn(service_name, callable, record_ctor, type_registry, ctx)
        }
        ValueExpr::ToolRef(id) => Ok(Value::from(id.0 as u64)),
        ValueExpr::ChildChartRef(id) => Ok(Value::from(id.0 as u64)),
        ValueExpr::Object(map) => {
            let mut resolved_map = Map::with_capacity(map.len());
            for (k, v) in map {
                resolved_map.insert(
                    k.clone(),
                    eval_value_expr(service_name, v, callables, record_ctor, type_registry, ctx)?,
                );
            }
            Ok(Value::Object(resolved_map))
        }
        ValueExpr::List(items) => {
            let mut resolved_arr = Vec::with_capacity(items.len());
            for item in items {
                resolved_arr.push(eval_value_expr(
                    service_name,
                    item,
                    callables,
                    record_ctor,
                    type_registry,
                    ctx,
                )?);
            }
            Ok(Value::Array(resolved_arr))
        }
    }
}

fn eval_starlark_input_fn(
    service_name: &str,
    callable: &CompiledCallable,
    record_ctor: Option<&OwnedFrozenValue>,
    type_registry: &starness_starlark::TypeRegistry,
    ctx: &Value,
) -> Result<Value, ChartRuntimeError> {
    starness_starlark::with_active_type_registry(type_registry, || {
        Module::with_temp_heap(|module| {
            let ctx_val = alloc_context_on_heap(&module, record_ctor, Some(type_registry), ctx)
                .map_err(|e| {
                    ChartRuntimeError::Execution(format!("service `{service_name}` input: {e}"))
                })?;

            // SAFETY: `module.frozen_heap()` retains a reference to `callable.func.owner()` for `'v`.
            let callable_val =
                unsafe { callable.func.owned_frozen_value(module.frozen_heap()) }.to_value();

            let mut eval = Evaluator::new(&module);
            let result = match callable.arity {
                CallableArity::One | CallableArity::OneOrTwo => {
                    eval.eval_function(callable_val, &[ctx_val], &[])
                }
                CallableArity::Two => {
                    let empty_ev = module.heap().alloc(AllocDict::EMPTY);
                    eval.eval_function(callable_val, &[ctx_val, empty_ev], &[])
                }
            }
            .map_err(|e| {
                ChartRuntimeError::Execution(format!("service `{service_name}` input: {e:#}"))
            })?;

            starness_starlark::value_to_driver_json(result).map_err(|e| {
                ChartRuntimeError::Execution(format!("service `{service_name}` input: {e:#}"))
            })
        })
    })
}

pub(crate) fn alloc_context_on_heap<'v>(
    module: &Module<'v>,
    record_ctor: Option<&OwnedFrozenValue>,
    type_registry: Option<&starness_starlark::TypeRegistry>,
    ctx: &Value,
) -> Result<StarlarkVal<'v>, String> {
    if let (Some(ctor), Value::Object(map)) = (record_ctor, ctx) {
        if let Some(reg) = type_registry
            && let Ok(shape) = starness_starlark::parse_type_expr(&ctor.value().to_string())
        {
            return starness_starlark::instantiate_record_with_registry(
                module, ctor, &shape, reg, ctx,
            )
            .map_err(|e| format!("{e:#}"));
        }
        // SAFETY: `module.frozen_heap()` keeps `ctor`'s owner heap alive for `'v`.
        let ctor_val = unsafe { ctor.owned_frozen_value(module.frozen_heap()) }.to_value();
        let mut named: Vec<(&str, StarlarkVal<'v>)> = Vec::with_capacity(map.len());
        for (k, v) in map {
            named.push((k.as_str(), json_to_starlark_value(v, module.heap())));
        }
        let mut eval = Evaluator::new(module);
        return eval
            .eval_function(ctor_val, &[], &named)
            .map_err(|e| format!("{e:#}"));
    }
    Ok(json_to_starlark_value(ctx, module.heap()))
}

fn json_to_starlark_value<'v>(json: &Value, heap: Heap<'v>) -> StarlarkVal<'v> {
    match json {
        Value::Null => StarlarkVal::new_none(),
        Value::Bool(b) => StarlarkVal::new_bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                heap.alloc(i)
            } else if let Some(u) = n.as_u64() {
                heap.alloc(u)
            } else {
                heap.alloc(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => heap.alloc_str(s).to_value(),
        Value::Array(items) => {
            heap.alloc(AllocList(items.iter().map(|v| json_to_starlark_value(v, heap))))
        }
        Value::Object(map) => heap.alloc(AllocDict(
            map.iter()
                .map(|(k, v)| (k.as_str(), json_to_starlark_value(v, heap))),
        )),
    }
}

fn state_matches_query(machine_id: &str, active_ids: &[String], query: &str) -> bool {
    active_ids
        .iter()
        .any(|active| StatePath::parse(active).matches_query(machine_id, query))
}

/// Readable labels for internal action names (Starlark reducer slots -> `assign <fn>`).
fn collect_reducer_slots(states: &IndexMap<StateId, StateNodeDef>, out: &mut HashSet<CallableId>) {
    for node in states.values() {
        for tr in node.on() {
            if let Some(AssignRef::StarlarkSlot(id)) = tr.assign() {
                out.insert(*id);
            }
        }
        for outcome in node.always().iter().chain(node.on_done().iter()) {
            if let Some(AssignRef::StarlarkSlot(id)) = outcome.assign {
                out.insert(id);
            }
        }
        for after_def in node.after() {
            for outcome in &after_def.outcomes {
                if let Some(AssignRef::StarlarkSlot(id)) = outcome.assign {
                    out.insert(id);
                }
            }
        }
        for inv in node.invoke() {
            for outcome in inv.on_done.iter().chain(inv.on_error.iter()) {
                if let Some(AssignRef::StarlarkSlot(id)) = outcome.assign {
                    out.insert(id);
                }
            }
        }
        if let Some(children) = node.children() {
            collect_reducer_slots(children, out);
        }
    }
}

pub(crate) fn trace_action_labels(chart: &CompiledChart) -> HashMap<String, String> {
    let mut reducers = HashSet::new();
    collect_reducer_slots(&chart.ir.states, &mut reducers);
    reducers
        .into_iter()
        .filter_map(|id| {
            let entry = chart.callable(id)?;
            Some((
                AssignRef::starlark_slot_name(id),
                format!("assign {}", entry.name),
            ))
        })
        .collect()
}

type BudgetEventQueue = Arc<std::sync::Mutex<std::collections::VecDeque<(String, Value)>>>;

fn new_budget_event_queue() -> (BudgetEventQueue, trace::BudgetEventSink) {
    let queue: BudgetEventQueue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let queue_ref = Arc::clone(&queue);
    let sink: trace::BudgetEventSink = Arc::new(move |ev_type, payload| {
        queue_ref
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back((ev_type, payload));
    });
    (queue, sink)
}

fn new_trace_hub_with_sink(
    chart: &CompiledChart,
    sink: Option<trace::BudgetEventSink>,
) -> Arc<TraceHub> {
    TraceHub::with_instance_context_and_sink(
        chart.ir.id.clone(),
        None,
        0,
        trace_action_labels(chart),
        trace::DEFAULT_HISTORY_CAPACITY,
        sink,
    )
}

fn new_instance_trace_hub_with_sink(
    chart: &CompiledChart,
    instance_id: String,
    base_seq: u64,
    history_cap: usize,
    sink: Option<trace::BudgetEventSink>,
) -> Arc<TraceHub> {
    TraceHub::with_instance_context_and_sink(
        chart.ir.id.clone(),
        Some(instance_id),
        base_seq,
        trace_action_labels(chart),
        history_cap,
        sink,
    )
}

/// Returns `true` if the root statechart declares at least one top-level `final_state`.
/// Machines without a top-level `final_state` are long-lived actors that never reach `Status::Done`.
pub fn machine_is_completable(ir: &MachineDef) -> bool {
    ir.states
        .values()
        .any(|node| matches!(node.kind, StateKind::Final { .. }))
}

fn actions_have_delayed_send(actions: &[ActionDef]) -> bool {
    actions.iter().any(|a| {
        matches!(
            a,
            ActionDef::Raise {
                delay: Some(_),
                ..
            } | ActionDef::SendTo {
                delay: Some(_),
                ..
            }
        )
    })
}

/// Returns `true` if any currently active state (or its active ancestor superstates) owns an
/// in-flight `invoke`, an `after` timer, or a delayed `raise_event` / `send_to`.
pub fn active_states_have_autonomous_work(ir: &MachineDef, active_paths: &[String]) -> bool {
    for raw_path in active_paths {
        let path = StatePath::parse(raw_path).strip_machine_prefix(&ir.id);
        let mut current_map = &ir.states;
        for seg in path.segments() {
            let Some(node) = current_map.get(seg) else {
                break;
            };
            if !node.invoke().is_empty()
                || !node.after().is_empty()
                || actions_have_delayed_send(node.entry())
                || node
                    .on()
                    .iter()
                    .any(|tr| actions_have_delayed_send(tr.actions()))
            {
                return true;
            }
            if let Some(states) = node.children() {
                current_map = states;
            } else {
                break;
            }
        }
    }
    false
}

/// Resolves the initial mutable context JSON for a chart launched with optional `raw_input`.
///
/// Rejects secret descriptors in `raw_input`. When the chart declares `input = InputRecord` and
/// `context = lambda inp: Ctx(...)`, validates `raw_input` against `InputRecord` and evaluates
/// the initializer callable without mutating `chart.ir.context`. Otherwise falls back to merging
/// `raw_input` into a clone of `chart.ir.context`.
pub fn eval_initial_context_for_input(
    chart: &CompiledChart,
    raw_input: Option<&Value>,
) -> anyhow::Result<Value> {
    if let Some(inp) = raw_input
        && !inp.is_null()
        && let Some(secret_path) = starness_ir::find_secret_marker_path(inp)
    {
        anyhow::bail!(
            "secret descriptor at `{secret_path}` cannot be passed into statechart `{}` launch input",
            chart.ir.id
        );
    }

    if let Some(slot) = chart.context_init_callable {
        let Some(entry) = chart.callable(slot) else {
            anyhow::bail!(
                "missing frozen context initializer callable `{slot}` for statechart `{}`",
                chart.ir.id
            );
        };
        let empty_obj = Value::Object(serde_json::Map::new());
        let inp_json = match raw_input {
            Some(v) if !v.is_null() => v,
            _ => &empty_obj,
        };
        let frozen_fn = &entry.func;
        return starness_starlark::with_active_type_registry(&chart.type_registry, || {
            Module::with_temp_heap(|module| {
                let inp_val = alloc_context_on_heap(
                    &module,
                    chart.input_record_type.as_ref(),
                    Some(&chart.type_registry),
                    inp_json,
                )
                .map_err(|e| {
                    anyhow::anyhow!(
                        "invalid launch input for statechart `{}`: {e}",
                        chart.ir.id
                    )
                })?;
                // SAFETY: `module.frozen_heap()` retains a reference to `frozen_fn.owner()` for `'v`.
                let callable_val =
                    unsafe { frozen_fn.owned_frozen_value(module.frozen_heap()) }.to_value();
                let mut eval = Evaluator::new(&module);
                let out_val = eval
                    .eval_function(callable_val, &[inp_val], &[])
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "context initializer callable for statechart `{}` failed: {e}",
                            chart.ir.id
                        )
                    })?;
                let ctx_json =
                    starness_starlark::value_to_plain_json(out_val, "statechart.context")
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "statechart `{}` initial context rejected: {e:#}",
                                chart.ir.id
                            )
                        })?;
                if !ctx_json.is_object() {
                    anyhow::bail!(
                        "statechart `{}` context initializer must return a dict or record",
                        chart.ir.id
                    );
                }
                Ok(ctx_json)
            })
        });
    }

    let mut ctx = chart.ir.context.clone();
    if let Some(inp) = raw_input
        && !inp.is_null()
    {
        merge_context_patch(&mut ctx, inp.clone())
            .map_err(|e| e.context(format!("invalid input for statechart `{}`", chart.ir.id)))?;
    }
    Ok(ctx)
}

/// Merges a JSON object patch (or replaces `base` if either is not an object) into `base`.
pub(crate) fn merge_context_patch(base: &mut Value, patch: Value) -> anyhow::Result<()> {
    match (base, patch) {
        (Value::Object(dst), Value::Object(src)) => {
            for (k, v) in src {
                dst.insert(k, v);
            }
            Ok(())
        }
        (dst, val) => {
            *dst = val;
            Ok(())
        }
    }
}

fn find_state_node<'a>(
    states: &'a IndexMap<StateId, StateNodeDef>,
    state_id: &str,
) -> Option<&'a StateNodeDef> {
    if let Some(node) = states.get(&StateId(state_id.to_owned())) {
        return Some(node);
    }
    for node in states.values() {
        if let Some(c) = node.children()
            && let Some(found) = find_state_node(c, state_id)
        {
            return Some(found);
        }
    }
    None
}

pub(crate) fn eval_final_state_output_slot(
    chart: &CompiledChart,
    state_id: &str,
    slot: CallableId,
    ctx: &Value,
) -> Result<Value, ChartRuntimeError> {
    let Some(entry) = chart.callable(slot) else {
        return Err(ChartRuntimeError::Execution(format!(
            "missing frozen output callable `{slot}` for final state `{state_id}`"
        )));
    };
    let frozen_fn = &entry.func;
    starness_starlark::with_active_type_registry(&chart.type_registry, || {
        Module::with_temp_heap(|module| {
            let ctx_val = alloc_context_on_heap(
                &module,
                chart.context_record_type.as_ref(),
                Some(&chart.type_registry),
                ctx,
            )
            .map_err(|e| {
                ChartRuntimeError::Execution(format!("final_state `{state_id}` output: {e}"))
            })?;
            // SAFETY: `module.frozen_heap()` retains a reference to `frozen_fn.owner()` for `'v`.
            let callable_val =
                unsafe { frozen_fn.owned_frozen_value(module.frozen_heap()) }.to_value();
            let mut eval = Evaluator::new(&module);
            let out_val = eval
                .eval_function(callable_val, &[ctx_val], &[])
                .map_err(|e| {
                    ChartRuntimeError::Execution(format!(
                        "final_state `{state_id}` output callable failed: {e}"
                    ))
                })?;
            starness_starlark::value_to_plain_json(out_val, "final_state.output").map_err(|e| {
                ChartRuntimeError::Execution(format!(
                    "final_state `{state_id}` output rejected: {e:#}"
                ))
            })
        })
    })
}

/// Evaluates the static or dynamic (`output = lambda ctx: ...`) output of terminal `state_id`.
pub fn eval_final_state_output(
    chart: &CompiledChart,
    state_id: &str,
    ctx: &Value,
) -> Result<Value, ChartRuntimeError> {
    let Some(node) = find_state_node(&chart.ir.states, state_id) else {
        return Ok(Value::Null);
    };
    match node.final_output() {
        Some(FinalOutput::DynamicSlot(slot)) => {
            eval_final_state_output_slot(chart, state_id, *slot, ctx)
        }
        Some(FinalOutput::Static(static_out)) => Ok(static_out.clone()),
        None => Ok(Value::Null),
    }
}

/// Synchronous statechart runner backed by the owned Harel statechart [`engine::Engine`].
pub struct StarnessSyncRunner {
    machine_id: String,
    chart: Arc<CompiledChart>,
    host: engine::ChartEngineHost,
    engine: engine::Engine,
    sim_clock: Option<SimulatedClock>,
    trace: Arc<TraceHub>,
    last_leaves: Vec<String>,
    pending_budget_events: Arc<std::sync::Mutex<std::collections::VecDeque<(String, Value)>>>,
}

/// Alias preserved for compatibility.
pub type ChartSyncRunner = StarnessSyncRunner;

impl StarnessSyncRunner {
    /// Compiles and starts a synchronous statechart interpreter with a deterministic simulated clock.
    pub fn start(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
    ) -> Result<Self, ChartRuntimeError> {
        let clock = SimulatedClock::new();
        Self::start_with_clock(chart, callbacks, Arc::new(clock.clone()), Some(clock))
    }

    /// Compiles and starts a synchronous statechart interpreter with a caller-supplied [`SimulatedClock`].
    pub fn start_with_sim_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        clock: SimulatedClock,
    ) -> Result<Self, ChartRuntimeError> {
        Self::start_with_clock(chart, callbacks, Arc::new(clock.clone()), Some(clock))
    }

    /// Compiles and starts a synchronous statechart interpreter with launch input and a deterministic simulated clock.
    pub fn start_with_input(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        input: Option<&Value>,
    ) -> Result<Self, ChartRuntimeError> {
        let initial_ctx = eval_initial_context_for_input(chart, input)
            .map_err(|e| ChartRuntimeError::Execution(format!("{e:#}")))?;
        let mut run_chart = chart.clone();
        run_chart.ir.context = initial_ctx;
        Self::start(&run_chart, callbacks)
    }

    /// Compiles and starts a synchronous statechart interpreter backed by wall-clock [`RealClock`].
    pub fn start_real_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
    ) -> Result<Self, ChartRuntimeError> {
        Self::start_with_clock(chart, callbacks, Arc::new(RealClock::new()), None)
    }

    fn start_with_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        clock: Arc<dyn EngineClock>,
        sim_clock: Option<SimulatedClock>,
    ) -> Result<Self, ChartRuntimeError> {
        let (pending_budget_events, sink) = new_budget_event_queue();
        let hub = new_trace_hub_with_sink(chart, Some(sink));
        Self::start_with_hub_queue_and_clock(
            chart,
            callbacks,
            hub,
            pending_budget_events,
            clock,
            sim_clock,
        )
    }

    pub(crate) fn start_with_parent_clock_and_input(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        parent: Option<(&Arc<TraceHub>, &str)>,
        clock: Arc<dyn EngineClock>,
        sim_clock: Option<SimulatedClock>,
        input: Option<&Value>,
    ) -> Result<Self, ChartRuntimeError> {
        let initial_ctx = eval_initial_context_for_input(chart, input)
            .map_err(|e| ChartRuntimeError::Execution(format!("{e:#}")))?;
        let mut run_chart = chart.clone();
        run_chart.ir.context = initial_ctx;
        Self::start_with_parent_and_clock(&run_chart, callbacks, parent, clock, sim_clock)
    }

    pub(crate) fn start_with_parent_and_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        parent: Option<(&Arc<TraceHub>, &str)>,
        clock: Arc<dyn EngineClock>,
        sim_clock: Option<SimulatedClock>,
    ) -> Result<Self, ChartRuntimeError> {
        let (pending_budget_events, sink) = new_budget_event_queue();
        let hub = match parent {
            Some((parent_hub, invoke_id)) => TraceHub::child_scope_with_sink(
                parent_hub,
                chart.ir.id.clone(),
                invoke_id.to_owned(),
                trace_action_labels(chart),
                Some(sink),
            ),
            None => new_trace_hub_with_sink(chart, Some(sink)),
        };
        Self::start_with_hub_queue_and_clock(
            chart,
            callbacks,
            hub,
            pending_budget_events,
            clock,
            sim_clock,
        )
    }

    fn start_with_hub_queue_and_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        hub: Arc<TraceHub>,
        pending_budget_events: BudgetEventQueue,
        clock: Arc<dyn EngineClock>,
        sim_clock: Option<SimulatedClock>,
    ) -> Result<Self, ChartRuntimeError> {
        validate_ir_for_runtime(&chart.ir)?;
        if let Some(budget) = &chart.ir.budget {
            hub.apply_budget(budget);
        }
        if let Some(override_b) = &callbacks.budget_override {
            hub.apply_budget_override(override_b);
        }

        let chart_arc = Arc::new(chart.clone());
        let graph = Arc::new(engine::IrGraph::from_ir(&chart_arc.ir));
        let host = engine::ChartEngineHost::new(
            Arc::clone(&chart_arc),
            callbacks,
            Some(Arc::clone(&hub)),
            0,
        )
        .with_clock(Arc::clone(&clock));
        let mut eng = engine::Engine::new(graph, clock);
        let (startup_report, startup_effects) = match eng.start(&host) {
            Ok(pair) => pair,
            Err(err) => {
                hub.emit(TraceEvent::Error {
                    message: err.to_string(),
                });
                return Err(err);
            }
        };
        let init_leaves = hub.strip_machine_prefix(eng.active_leaf_full_ids());
        hub.emit(TraceEvent::Started {
            states: init_leaves.clone(),
            actions: hub.label_actions(startup_report.actions.iter().map(String::as_str)),
            context: eng.context().clone(),
            status: eng.status().as_str().to_owned(),
        });

        let mut runner = Self {
            machine_id: chart.ir.id.clone(),
            chart: chart_arc,
            host,
            engine: eng,
            sim_clock,
            trace: hub,
            last_leaves: init_leaves,
            pending_budget_events,
        };
        runner.drain_effects_and_budget(startup_effects)?;
        Ok(runner)
    }

    fn emit_transition_record(&mut self, event: &engine::EngineEvent, report: &engine::StepReport) {
        let to = self
            .trace
            .strip_machine_prefix(self.engine.active_leaf_full_ids());
        let from = std::mem::replace(&mut self.last_leaves, to.clone());
        self.trace.emit(TraceEvent::Transition {
            event: TraceEventInfo {
                event_type: event.event_type().to_owned(),
                payload: event.payload().into_owned(),
                origin: engine::origin_to_value(event.origin()),
            },
            from,
            to,
            actions: self
                .trace
                .label_actions(report.actions.iter().map(String::as_str)),
            changed: report.changed,
            unhandled: report.unhandled,
            context: self.engine.context().clone(),
            status: self.engine.status().as_str().to_owned(),
            output: self.engine.output().clone(),
            error: self.engine.error().map(str::to_owned),
        });
    }

    fn drain_effects_and_budget(
        &mut self,
        initial: engine::StepEffects,
    ) -> Result<(), ChartRuntimeError> {
        let mut pending_starts: Vec<engine::InvokeSpec> = initial.start_invokes;
        let mut completions: std::collections::VecDeque<(
            engine::InvokeSpec,
            Result<Value, anyhow::Error>,
        )> = std::collections::VecDeque::new();

        loop {
            if self.engine.status() != MachineStatus::Running {
                break;
            }

            if !pending_starts.is_empty() {
                let batch = std::mem::take(&mut pending_starts);
                for spec in batch {
                    let result = self.host.run_sync_invoke(&spec);
                    if let Err(err) = &result
                        && let Some(abort_msg) = engine::extract_fatal_abort(err)
                    {
                        let _ = self.engine.abort(abort_msg.clone());
                        self.trace.emit(TraceEvent::Error { message: abort_msg });
                        return Ok(());
                    }
                    completions.push_back((spec, result));
                }
                continue;
            }

            if let Some((spec, result)) = completions.pop_front() {
                if !self.engine.complete_invoke_token(spec.owner_node, spec.token) {
                    continue;
                }
                let ev = match result {
                    Ok(output) => engine::EngineEvent::done_actor(
                        spec.owner_node,
                        spec.ordinal,
                        &spec.invoke_id,
                        output,
                    ),
                    Err(err) => engine::EngineEvent::error_actor(
                        spec.owner_node,
                        spec.ordinal,
                        &spec.invoke_id,
                        format!("{err:#}"),
                    ),
                };
                let (report, effects) = self.engine.step(&ev, &self.host)?;
                self.emit_transition_record(&ev, &report);
                completions.retain(|(s, _)| !effects.cancel_invokes.contains(&s.token));
                pending_starts.extend(effects.start_invokes);
                continue;
            }

            let next_budget = self
                .pending_budget_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front();
            if let Some((ev_type, payload)) = next_budget {
                let ev = engine::EngineEvent::external(ev_type, payload);
                let (report, effects) = self.engine.step(&ev, &self.host)?;
                self.emit_transition_record(&ev, &report);
                completions.retain(|(s, _)| !effects.cancel_invokes.contains(&s.token));
                pending_starts.extend(effects.start_invokes);
                continue;
            }

            break;
        }
        Ok(())
    }

    /// Returns the cumulative token and cost usage report for this run.
    pub fn usage_report(&self) -> UsageReport {
        self.trace.usage_report()
    }

    /// Returns a persistable snapshot of this run's usage tracker state.
    pub fn usage_snapshot(&self) -> UsageSnapshot {
        self.trace.usage_snapshot()
    }

    /// Subscribes to this run's lossless trace (history replayed first, then live records).
    pub fn subscribe_traces(&self) -> TraceReceiver {
        self.trace.subscribe()
    }

    /// Returns this run's [`TraceHub`] (e.g. to [`TraceHub::close`] it when done).
    pub fn trace_hub(&self) -> Arc<TraceHub> {
        Arc::clone(&self.trace)
    }

    /// Returns the machine's current lifecycle [`MachineStatus`].
    pub fn status(&self) -> MachineStatus {
        self.engine.status()
    }

    /// Returns the terminal error message recorded when the machine entered [`MachineStatus::Error`].
    pub fn error(&self) -> Option<&str> {
        self.engine.error()
    }

    /// Returns the non-normal [`StopReason`], if the machine was cancelled or aborted.
    pub fn stop_reason(&self) -> Option<&StopReason> {
        self.engine.stop_reason()
    }

    /// Advances simulated time by `ms` milliseconds and fires any due `after(...)` or delayed `raise` timers.
    pub fn advance_ms(&mut self, ms: f64) -> Result<(), ChartRuntimeError> {
        let now_ms = match &self.sim_clock {
            Some(clock) => clock.advance_ms(ms),
            None => self.engine.clock().now_ms(),
        };
        while let Some(ev) = self.engine.pop_due_timer(now_ms) {
            if self.engine.status() != MachineStatus::Running {
                break;
            }
            let (report, effects) = self.engine.step(&ev, &self.host)?;
            self.emit_transition_record(&ev, &report);
            self.drain_effects_and_budget(effects)?;
        }
        Ok(())
    }

    /// Sends an event without payload.
    pub fn send(&mut self, event_type: &str) -> Result<(), ChartRuntimeError> {
        self.send_with_payload(event_type, Value::Null)
    }

    /// Sends an event with a JSON payload object.
    pub fn send_with_payload(
        &mut self,
        event_type: &str,
        payload: Value,
    ) -> Result<(), ChartRuntimeError> {
        if self.engine.status() != MachineStatus::Running {
            self.trace.emit(TraceEvent::EventDropped {
                event_type: event_type.to_owned(),
                reason: "machine_not_running".to_owned(),
            });
            return Ok(());
        }
        let ev = engine::EngineEvent::external(event_type, payload);
        let (report, effects) = self.engine.step(&ev, &self.host)?;
        self.emit_transition_record(&ev, &report);
        self.drain_effects_and_budget(effects)
    }

    /// Returns the active leaf state IDs.
    pub fn state_ids(&self) -> Vec<String> {
        self.engine.active_leaf_full_ids()
    }

    /// Returns active relative state paths stripped of `<machine_id>.` prefix.
    pub fn active_states(&self) -> Vec<String> {
        self.engine.active_leaf_rel_ids()
    }

    /// Checks whether `state` is currently active.
    pub fn is_in(&self, state: &str) -> bool {
        let stripped = state
            .strip_prefix(&format!("{}.", self.machine_id))
            .unwrap_or(state);
        if self.engine.matches_state_id(&StateId::new(stripped)) {
            return true;
        }
        state_matches_query(&self.machine_id, &self.engine.active_leaf_full_ids(), state)
    }

    /// Returns the union of `tags` across all currently active states (including active ancestors).
    pub fn active_tags(&self) -> Vec<String> {
        self.engine.active_tags()
    }

    /// Returns `true` if any currently active state carries `tag`.
    pub fn has_tag(&self, tag: &str) -> bool {
        self.active_tags().iter().any(|t| t == tag)
    }

    /// Returns the machine's final `output` (`Value::Null` until `Done` or when unset).
    pub fn output(&self) -> &Value {
        self.engine.output()
    }

    /// Evaluates the terminal output (including dynamic `final_state(output = lambda ctx: ...)`).
    pub fn resolved_output(&self) -> Result<Value, ChartRuntimeError> {
        if !self.output().is_null() {
            return Ok(self.output().clone());
        }
        if self.is_done() {
            let ctx = self.context();
            for st in self.active_states() {
                let out = eval_final_state_output(&self.chart, &st, ctx)?;
                if !out.is_null() {
                    return Ok(out);
                }
            }
        }
        Ok(self.output().clone())
    }

    /// Drains events emitted by `emit_event(...)` actions.
    pub fn take_emitted(&mut self) -> Vec<crate::engine::EmittedEvent> {
        self.engine.take_emitted()
    }

    /// Drains values written by `log_action(...)` actions.
    pub fn take_logs(&mut self) -> Vec<crate::engine::LogEntry> {
        self.engine.take_logs()
    }

    /// Returns the current extended state context.
    pub fn context(&self) -> &Value {
        self.engine.context()
    }

    /// Returns `true` once the root machine has reached a top-level `final_state`.
    pub fn is_done(&self) -> bool {
        self.engine.is_done()
    }

    /// Captures a resumable [`EngineSnapshot`] of the runner.
    pub fn snapshot(&self) -> EngineSnapshot {
        self.engine.snapshot()
    }
}

/// Asynchronous Tokio actor runner backed by the owned Harel statechart [`engine::ActorHandle`].
#[derive(Clone)]
pub struct StarnessActor {
    machine_id: String,
    chart: Arc<CompiledChart>,
    trace: Arc<TraceHub>,
    inner: engine::ActorHandle,
}

/// Alias preserved for compatibility.
pub type ChartActor = StarnessActor;

impl StarnessActor {
    /// Spawns the compiled statechart onto the current Tokio runtime.
    pub fn spawn(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = engine::actor_channel();
        let hub = new_trace_hub_with_sink(chart, Some(sender.budget_event_sink()));
        Self::spawn_with_channel(chart, callbacks, hub, 0, None, None, sender, receiver)
    }

    /// Spawns the compiled statechart onto the current Tokio runtime using a caller-supplied [`EngineClock`].
    pub fn spawn_with_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        clock: Arc<dyn EngineClock>,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = engine::actor_channel();
        let hub = new_trace_hub_with_sink(chart, Some(sender.budget_event_sink()));
        Self::spawn_with_channel_and_clock(
            chart,
            callbacks,
            hub,
            0,
            None,
            None,
            clock,
            sender,
            receiver,
        )
    }

    /// Fires any timers currently due according to the actor's engine clock and returns how many fired.
    pub async fn fire_due_timers(&self) -> Result<usize, ChartRuntimeError> {
        self.inner.fire_due_timers().await
    }

    /// Spawns the compiled statechart onto the current Tokio runtime with optional launch input.
    pub fn spawn_with_input(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        input: Option<&Value>,
    ) -> Result<Self, ChartRuntimeError> {
        let initial_ctx = eval_initial_context_for_input(chart, input)
            .map_err(|e| ChartRuntimeError::Execution(format!("{e:#}")))?;
        let mut run_chart = chart.clone();
        run_chart.ir.context = initial_ctx;
        Self::spawn(&run_chart, callbacks)
    }

    /// Spawns the compiled statechart resuming directly from a persisted [`EngineSnapshot`].
    pub fn spawn_from_snapshot(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        snapshot: EngineSnapshot,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = engine::actor_channel();
        let hub = new_trace_hub_with_sink(chart, Some(sender.budget_event_sink()));
        Self::spawn_with_channel(chart, callbacks, hub, 0, Some(snapshot), None, sender, receiver)
    }

    /// Spawns a multi-instance actor carrying `instance_id` on every [`TraceRecord`] and starting
    /// its trace sequence counter after `base_seq`.
    pub fn spawn_instance(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        instance_id: impl Into<String>,
        base_seq: u64,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = engine::actor_channel();
        let hub = new_instance_trace_hub_with_sink(
            chart,
            instance_id.into(),
            base_seq,
            256,
            Some(sender.budget_event_sink()),
        );
        Self::spawn_with_channel(chart, callbacks, hub, 0, None, None, sender, receiver)
    }

    /// Spawns a multi-instance actor with an explicit `instance_id`, starting trace sequence
    /// offset, and caller-supplied [`EngineClock`].
    pub fn spawn_instance_with_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        instance_id: impl Into<String>,
        base_seq: u64,
        clock: Arc<dyn EngineClock>,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = engine::actor_channel();
        let hub = TraceHub::with_options(
            chart.ir.id.clone(),
            Some(instance_id.into()),
            base_seq,
            trace_action_labels(chart),
            256,
            Some(sender.budget_event_sink()),
            None,
            None,
        );
        Self::spawn_with_channel_and_clock(
            chart,
            callbacks,
            hub,
            0,
            None,
            None,
            clock,
            sender,
            receiver,
        )
    }

    /// Spawns a multi-instance actor resuming directly from a persisted [`EngineSnapshot`]
    /// and optional persisted [`UsageSnapshot`].
    pub fn spawn_instance_from_snapshot(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        instance_id: impl Into<String>,
        base_seq: u64,
        snapshot: EngineSnapshot,
        usage_snapshot: Option<UsageSnapshot>,
    ) -> Result<Self, ChartRuntimeError> {
        Self::spawn_instance_from_snapshot_with_clock(
            chart,
            callbacks,
            instance_id,
            base_seq,
            snapshot,
            usage_snapshot,
            Arc::new(RealClock::new()),
        )
    }

    /// Spawns a multi-instance actor resuming from a persisted [`EngineSnapshot`] using a
    /// caller-supplied [`EngineClock`].
    pub fn spawn_instance_from_snapshot_with_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        instance_id: impl Into<String>,
        base_seq: u64,
        snapshot: EngineSnapshot,
        usage_snapshot: Option<UsageSnapshot>,
        clock: Arc<dyn EngineClock>,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = engine::actor_channel();
        let hub = TraceHub::with_options(
            chart.ir.id.clone(),
            Some(instance_id.into()),
            base_seq,
            trace_action_labels(chart),
            256,
            Some(sender.budget_event_sink()),
            None,
            usage_snapshot,
        );
        Self::spawn_with_channel_and_clock(
            chart,
            callbacks,
            hub,
            0,
            Some(snapshot),
            None,
            clock,
            sender,
            receiver,
        )
    }

    /// Spawns a root actor whose usage rolls up into a shared parent [`UsageTracker`]
    /// (for example, a suite-wide budget tracker across concurrent eval trials).
    pub(crate) fn spawn_with_parent_usage(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        parent_usage: Option<Arc<UsageTracker>>,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = engine::actor_channel();
        let hub = TraceHub::with_options(
            chart.ir.id.clone(),
            None,
            0,
            trace_action_labels(chart),
            trace::DEFAULT_HISTORY_CAPACITY,
            Some(sender.budget_event_sink()),
            parent_usage,
            None,
        );
        Self::spawn_with_channel(chart, callbacks, hub, 0, None, None, sender, receiver)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_parent_depth_clock_and_input(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        parent: Option<(&Arc<TraceHub>, &str)>,
        nesting_depth: u32,
        parent_mailbox: Option<engine::ActorMailbox>,
        clock: Arc<dyn EngineClock>,
        input: Option<&Value>,
    ) -> Result<Self, ChartRuntimeError> {
        let initial_ctx = eval_initial_context_for_input(chart, input)
            .map_err(|e| ChartRuntimeError::Execution(format!("{e:#}")))?;
        let mut run_chart = chart.clone();
        run_chart.ir.context = initial_ctx;
        let (sender, receiver) = engine::actor_channel();
        let sink = Some(sender.budget_event_sink());
        let hub = match parent {
            Some((parent_hub, invoke_id)) => TraceHub::child_scope_with_sink(
                parent_hub,
                run_chart.ir.id.clone(),
                invoke_id.to_owned(),
                trace_action_labels(&run_chart),
                sink,
            ),
            None => new_trace_hub_with_sink(&run_chart, sink),
        };
        Self::spawn_with_channel_and_clock(
            &run_chart,
            callbacks,
            hub,
            nesting_depth,
            None,
            parent_mailbox,
            clock,
            sender,
            receiver,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_channel(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        hub: Arc<TraceHub>,
        nesting_depth: u32,
        snapshot: Option<EngineSnapshot>,
        parent_mailbox: Option<engine::ActorMailbox>,
        sender: engine::ActorSender,
        receiver: engine::ActorReceiver,
    ) -> Result<Self, ChartRuntimeError> {
        Self::spawn_with_channel_and_clock(
            chart,
            callbacks,
            hub,
            nesting_depth,
            snapshot,
            parent_mailbox,
            Arc::new(RealClock::new()),
            sender,
            receiver,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_channel_and_clock(
        chart: &CompiledChart,
        callbacks: HostCallbacks,
        hub: Arc<TraceHub>,
        nesting_depth: u32,
        snapshot: Option<EngineSnapshot>,
        parent_mailbox: Option<engine::ActorMailbox>,
        clock: Arc<dyn EngineClock>,
        sender: engine::ActorSender,
        receiver: engine::ActorReceiver,
    ) -> Result<Self, ChartRuntimeError> {
        validate_ir_for_runtime(&chart.ir)?;
        if let Some(budget) = &chart.ir.budget {
            hub.apply_budget(budget);
        }
        if let Some(override_b) = &callbacks.budget_override {
            hub.apply_budget_override(override_b);
        }
        let chart_arc = Arc::new(chart.clone());
        let graph = Arc::new(engine::IrGraph::from_ir(&chart_arc.ir));
        let host = engine::ChartEngineHost::new(
            Arc::clone(&chart_arc),
            callbacks,
            Some(Arc::clone(&hub)),
            nesting_depth,
        )
        .with_parent_mailbox(parent_mailbox)
        .with_clock(Arc::clone(&clock));
        let inner = engine::ActorHandle::spawn_with_channel_and_clock(
            graph,
            host,
            Arc::clone(&hub),
            snapshot,
            clock,
            sender,
            receiver,
        )?;
        Ok(Self {
            machine_id: chart.ir.id.clone(),
            chart: chart_arc,
            trace: hub,
            inner,
        })
    }

    pub(crate) fn mailbox(&self) -> engine::ActorMailbox {
        self.inner.mailbox()
    }

    /// Returns the cumulative token and cost usage report for this run.
    pub fn usage_report(&self) -> UsageReport {
        self.trace.usage_report()
    }

    /// Returns a persistable snapshot of this run's usage tracker state.
    pub fn usage_snapshot(&self) -> UsageSnapshot {
        self.trace.usage_snapshot()
    }

    /// Subscribes to this run's lossless trace (history replayed first, then live records).
    /// The receiver can be moved to any task or thread.
    pub fn subscribe_traces(&self) -> TraceReceiver {
        self.trace.subscribe()
    }

    /// Returns this run's [`TraceHub`] (e.g. to [`TraceHub::close`] it when done).
    pub fn trace_hub(&self) -> Arc<TraceHub> {
        Arc::clone(&self.trace)
    }

    /// Spawns the compiled statechart with all built-in `@starness/*` runtime drivers enabled.
    pub fn spawn_with_builtins(chart: &CompiledChart) -> Result<Self, ChartRuntimeError> {
        Self::spawn(chart, HostCallbacks::with_builtins())
    }

    /// Subscribes to live state/status updates from the actor.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<ActorView> {
        self.inner.subscribe()
    }

    /// Sends an event and waits until the macrostep completes.
    pub async fn send(&self, event_type: &str) -> Result<(), ChartRuntimeError> {
        self.inner
            .send_and_wait(engine::EngineEvent::external(event_type, Value::Null))
            .await
    }

    /// Sends an event with a JSON payload and waits until the macrostep completes.
    pub async fn send_with_payload(
        &self,
        event_type: &str,
        payload: Value,
    ) -> Result<(), ChartRuntimeError> {
        self.inner
            .send_and_wait(engine::EngineEvent::external(event_type, payload))
            .await
    }

    /// Returns active relative state paths stripped of `<machine_id>.` prefix.
    pub fn active_states(&self) -> Vec<String> {
        self.inner
            .view()
            .state_ids
            .into_iter()
            .map(|s| {
                StatePath::parse(&s)
                    .strip_machine_prefix(&self.machine_id)
                    .as_dotted()
            })
            .collect()
    }

    /// Checks whether `state` is currently active in the actor's live view.
    pub fn is_in(&self, state: &str) -> bool {
        state_matches_query(&self.machine_id, &self.inner.view().state_ids, state)
    }

    /// Returns `true` once the actor has reached a top-level `final_state`.
    pub fn is_done(&self) -> bool {
        self.inner.view().is_done()
    }

    /// Returns the actor's final `output` once completed.
    pub fn output(&self) -> Value {
        self.inner.view().output().clone()
    }

    /// Evaluates the actor's terminal output (including dynamic `final_state(output = lambda ctx: ...)`).
    pub async fn resolved_output(&self) -> Result<Value, ChartRuntimeError> {
        let out = self.output();
        if !out.is_null() {
            return Ok(out);
        }
        if self.is_done() {
            let ctx = self.context().await?;
            for st in self.active_states() {
                let eval_out = eval_final_state_output(&self.chart, &st, &ctx)?;
                if !eval_out.is_null() {
                    return Ok(eval_out);
                }
            }
        }
        Ok(Value::Null)
    }

    /// Fetches a snapshot of the actor's current extended state context.
    pub async fn context(&self) -> Result<Value, ChartRuntimeError> {
        let snap = self.inner.snapshot().await?;
        Ok(snap.context)
    }

    /// Fetches a full resumable [`EngineSnapshot`] from the actor.
    pub async fn snapshot(&self) -> Result<EngineSnapshot, ChartRuntimeError> {
        self.inner.snapshot().await
    }

    /// Waits reactively until the actor finishes (`MachineStatus::Done`) or stops/errors.
    pub async fn wait_done(&self) -> Result<(), ChartRuntimeError> {
        let view = self.inner.wait_done().await;
        if let Some(err) = view.error() {
            return Err(ChartRuntimeError::Execution(err.to_owned()));
        }
        Ok(())
    }

    /// Waits reactively until `state` becomes active (or fails if the actor terminates elsewhere).
    pub async fn wait_for_state(&self, state: &str) -> Result<(), ChartRuntimeError> {
        let mut rx = self.inner.subscribe();
        loop {
            {
                let view = rx.borrow();
                if state_matches_query(&self.machine_id, &view.state_ids, state) {
                    return Ok(());
                }
                if let Some(err) = view.error() {
                    return Err(ChartRuntimeError::Execution(err.to_owned()));
                }
                if view.status() != MachineStatus::Running {
                    return Err(ChartRuntimeError::Execution(format!(
                        "actor stopped in {:?} before reaching `{state}`",
                        view.state_ids
                    )));
                }
            }
            if rx.changed().await.is_err() {
                return Err(ChartRuntimeError::Execution(format!(
                    "actor channel closed before reaching `{state}`"
                )));
            }
        }
    }

    /// Gracefully stops the actor task.
    pub async fn stop(&self) {
        self.inner.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use starness_starlark::{compile_starlark_file, compile_starlark_str};

    use super::*;

    fn load_order_workflow() -> CompiledChart {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/order_workflow.star");
        compile_starlark_file(path, None).expect("order_workflow.star must compile")
    }

    #[test]
    fn guard_false_path_keeps_machine_in_validating() {
        let chart = load_order_workflow();
        let mut runner =
            ChartSyncRunner::start(&chart, HostCallbacks::new()).expect("runner should start");

        assert!(runner.is_in("validating"));
        runner
            .send_with_payload("APPROVED", json!({"amount": 2500}))
            .expect("send APPROVED");

        assert!(runner.is_in("validating"));
        assert!(!runner.is_in("processing"));
    }

    #[test]
    fn guard_true_enters_compound_state_and_invokes_charge_card_once() {
        let chart = load_order_workflow();
        let charge_calls = Arc::new(AtomicUsize::new(0));
        let charge_calls_clone = Arc::clone(&charge_calls);

        let callbacks = HostCallbacks::new().on_action("CHARGE_CARD", move |_ctx, _ev| {
            charge_calls_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let mut runner = ChartSyncRunner::start(&chart, callbacks).expect("runner should start");
        runner
            .send_with_payload("APPROVED", json!({"amount": 250}))
            .expect("send APPROVED");

        assert!(
            runner.is_in("processing.charging") || runner.is_in("charging"),
            "active states: {:?}",
            runner.state_ids()
        );
        assert_eq!(charge_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pure_starlark_reducer_updates_attempts_and_transitions_to_failed() {
        let chart = load_order_workflow();
        let mut runner =
            ChartSyncRunner::start(&chart, HostCallbacks::new()).expect("runner should start");

        runner
            .send_with_payload("APPROVED", json!({"amount": 250}))
            .expect("enter charging");
        runner.send("CHARGE_ERR").expect("send CHARGE_ERR");

        assert!(runner.is_in("failed"));
        assert!(runner.is_done());
        assert_eq!(runner.context()["attempts"], json!(1));
    }

    #[test]
    fn parent_superstate_handles_cancel_from_nested_child() {
        let chart = load_order_workflow();
        let mut runner =
            ChartSyncRunner::start(&chart, HostCallbacks::new()).expect("runner should start");

        runner
            .send_with_payload("APPROVED", json!({"amount": 250}))
            .expect("enter processing.charging");
        assert!(runner.is_in("charging"));

        runner.send("CANCEL").expect("parent processing handles CANCEL");
        assert!(runner.is_in("rejected"));
        assert!(runner.is_done());
    }

    #[tokio::test]
    async fn tokio_async_actor_reaches_fulfilled_and_invokes_notify_user() {
        let chart = load_order_workflow();
        let notify_calls = Arc::new(AtomicUsize::new(0));
        let notify_clone = Arc::clone(&notify_calls);

        let callbacks = HostCallbacks::new().on_action("NOTIFY_USER", move |_ctx, _ev| {
            notify_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let actor = ChartActor::spawn(&chart, callbacks).expect("spawn actor");
        actor
            .send_with_payload("APPROVED", json!({"amount": 400}))
            .await
            .expect("send APPROVED");
        assert!(actor.is_in("charging"));

        actor.send("CHARGE_OK").await.expect("send CHARGE_OK");
        assert!(actor.is_in("fulfilled"));
        assert!(actor.is_done());
        assert_eq!(notify_calls.load(Ordering::SeqCst), 1);

        actor.stop().await;
    }

    #[test]
    fn record_context_state_space_internal_transition_and_guard_combinators_execute() {
        let src = r#"
OrderCtx = record(limit = int, attempts = int)
S = state_space("validating", "fulfilled", "rejected")

def under_limit(ctx: OrderCtx, event: dict) -> bool:
    return event.get("amount", 0) <= ctx.limit

def bump_attempts(ctx: OrderCtx, event: dict) -> OrderCtx:
    return OrderCtx(limit = ctx.limit, attempts = ctx.attempts + 1)

chart = machine(
    id = "enhanced_dsl",
    initial = S.validating,
    context = OrderCtx(limit = 500, attempts = 0),
    states = {
        S.validating: state(
            on = [
                internal_transition(event = "PING", assign = bump_attempts),
                transition(
                    event = "SUBMIT",
                    target = S.fulfilled,
                    guard = all_of(under_limit, not_(named_guard("IS_FRAUD"))),
                ),
                transition(event = "SUBMIT", target = S.rejected),
            ],
        ),
        S.fulfilled: final_state(),
        S.rejected: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("enhanced.star", src, None).expect("compile enhanced DSL");
        let callbacks = HostCallbacks::new().on_guard("IS_FRAUD", |_ctx, ev| {
            Ok(ev.payload.get("fraud").and_then(Value::as_bool).unwrap_or(false))
        });

        let mut runner = ChartSyncRunner::start(&chart, callbacks).expect("start runner");
        runner.send("PING").expect("internal transition 1");
        runner.send("PING").expect("internal transition 2");
        assert!(runner.is_in("validating"));
        assert_eq!(runner.context()["attempts"], json!(2));

        runner
            .send_with_payload("SUBMIT", json!({"amount": 300, "fraud": false}))
            .expect("submit valid order");
        assert!(runner.is_in("fulfilled"));
        assert!(runner.is_done());
    }

    #[test]
    fn sync_invoke_passes_output_to_starlark_reducer_and_transitions() {
        let src = r#"
CheckoutCtx = record(amount = int, receipt_id = str, error = str)
S = state_space("idle", "charging", "paid", "declined")
Service = enum("STRIPE_CHARGE")

def store_receipt(ctx: CheckoutCtx, event: dict) -> CheckoutCtx:
    out = event.get("output", {})
    return CheckoutCtx(
        amount = ctx.amount,
        receipt_id = out.get("receipt_id", ""),
        error = "",
    )

def store_error(ctx: CheckoutCtx, event: dict) -> CheckoutCtx:
    return CheckoutCtx(
        amount = ctx.amount,
        receipt_id = "",
        error = str(event.get("error", "unknown")),
    )

chart = machine(
    id = "checkout_sync_invoke",
    initial = S.idle,
    context = CheckoutCtx(amount = 4900, receipt_id = "", error = ""),
    states = {
        S.idle: state(
            on = [transition(event = "PAY", target = S.charging)],
        ),
        S.charging: state(
            invoke = invoke(
                src = Service.STRIPE_CHARGE,
                id = "stripe_charge",
                input = {"currency": "USD"},
                on_done = outcome(target = S.paid, assign = store_receipt),
                on_error = outcome(target = S.declined, assign = store_error),
            ),
        ),
        S.paid: final_state(),
        S.declined: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("checkout_invoke.star", src, None).expect("compile");

        let ok_callbacks = HostCallbacks::new().on_sync_service("STRIPE_CHARGE", |_exec, ctx, input| {
            assert_eq!(ctx["amount"], json!(4900));
            assert_eq!(input["currency"], json!("USD"));
            Ok(json!({"receipt_id": "rcpt_9988"}))
        });

        let mut runner = ChartSyncRunner::start(&chart, ok_callbacks).expect("start");
        runner.send("PAY").expect("PAY triggers sync invoke");
        assert!(runner.is_in("paid"));
        assert!(runner.is_done());
        assert_eq!(runner.context()["receipt_id"], json!("rcpt_9988"));

        let err_callbacks = HostCallbacks::new().on_sync_service("STRIPE_CHARGE", |_exec, _ctx, _inp| {
            anyhow::bail!("card_declined")
        });

        let mut err_runner = ChartSyncRunner::start(&chart, err_callbacks).expect("start");
        err_runner.send("PAY").expect("PAY triggers failing invoke");
        assert!(err_runner.is_in("declined"));
        assert!(err_runner.is_done());
        assert!(
            err_runner.context()["error"]
                .as_str()
                .unwrap_or_default()
                .contains("card_declined")
        );
    }

    #[tokio::test]
    async fn async_tokio_invoke_executes_and_cancels_cleanly_on_state_exit() {
        let src = r#"
S = state_space("idle", "authorizing", "authorized", "cancelled", "failed")

def save_token(ctx: dict, event: dict) -> dict:
    next_ctx = dict(ctx)
    next_ctx["token"] = event.get("output", {}).get("token", "")
    return next_ctx

chart = machine(
    id = "async_payment",
    initial = S.idle,
    context = {"token": ""},
    states = {
        S.idle: state(
            on = [transition(event = "BEGIN", target = S.authorizing)],
        ),
        S.authorizing: state(
            invoke = invoke(
                src = "AUTHORIZE_PAYMENT",
                on_done = outcome(target = S.authorized, assign = save_token),
                on_error = S.failed,
            ),
            on = [
                transition(event = "CANCEL", target = S.cancelled),
            ],
        ),
        S.authorized: final_state(),
        S.cancelled: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("async_payment.star", src, None).expect("compile");

        let ok_callbacks =
            HostCallbacks::new().on_async_service("AUTHORIZE_PAYMENT", |_exec, _ctx, _input| async move {
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                Ok(json!({"token": "tok_live_abc"}))
            });

        let actor = ChartActor::spawn(&chart, ok_callbacks).expect("spawn");
        actor.send("BEGIN").await.expect("BEGIN");
        actor.wait_done().await.expect("wait_done");
        assert!(actor.is_in("authorized"));
        assert_eq!(actor.context().await.unwrap()["token"], json!("tok_live_abc"));
        actor.stop().await;

        let slow_callbacks =
            HostCallbacks::new().on_async_service("AUTHORIZE_PAYMENT", |_exec, _ctx, _input| async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok(json!({"token": "should_never_arrive"}))
            });

        let cancel_actor = ChartActor::spawn(&chart, slow_callbacks).expect("spawn");
        cancel_actor.send("BEGIN").await.expect("BEGIN");
        assert!(cancel_actor.is_in("authorizing"));
        cancel_actor.send("CANCEL").await.expect("CANCEL");
        assert!(cancel_actor.is_in("cancelled"));
        assert!(cancel_actor.is_done());
        assert_eq!(cancel_actor.context().await.unwrap()["token"], json!(""));
        cancel_actor.stop().await;
    }

    #[test]
    fn always_and_after_with_dynamic_starlark_backoff_execute_deterministically() {
        let src = r#"
RetryCtx = record(attempts = int, max_attempts = int)
S = state_space("connecting", "decide_retry", "backoff_wait", "connected", "exhausted")

def can_retry(ctx: RetryCtx, event: dict) -> bool:
    return ctx.attempts < ctx.max_attempts

def inc_attempts(ctx: RetryCtx, event: dict) -> RetryCtx:
    return RetryCtx(attempts = ctx.attempts + 1, max_attempts = ctx.max_attempts)

def backoff_ms(ctx: RetryCtx, event: dict) -> int:
    return 100 * (1 << (ctx.attempts - 1))

chart = machine(
    id = "retry_backoff",
    initial = S.connecting,
    context = RetryCtx(attempts = 0, max_attempts = 2),
    states = {
        S.connecting: state(
            on = [
                transition(event = "OK", target = S.connected),
                transition(event = "FAIL", target = S.decide_retry, assign = inc_attempts),
            ],
            after = after(delay = 1000, target = S.decide_retry, assign = inc_attempts),
        ),
        S.decide_retry: state(
            always = [
                outcome(target = S.backoff_wait, guard = can_retry),
                S.exhausted,
            ],
        ),
        S.backoff_wait: state(
            after = after(delay = backoff_ms, target = S.connecting),
        ),
        S.connected: final_state(),
        S.exhausted: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("retry_backoff.star", src, None).expect("compile");
        let mut runner = ChartSyncRunner::start(&chart, HostCallbacks::new()).expect("start");

        assert!(runner.is_in("connecting"));
        runner.advance_ms(999.0).expect("not yet");
        assert!(runner.is_in("connecting"));
        runner.advance_ms(1.0).expect("1000ms elapsed");
        assert!(runner.is_in("backoff_wait"));
        assert_eq!(runner.context()["attempts"], json!(1));

        runner.advance_ms(99.0).expect("99ms < 100ms");
        assert!(runner.is_in("backoff_wait"));
        runner.advance_ms(1.0).expect("100ms elapsed -> back to connecting");
        assert!(runner.is_in("connecting"));

        runner.send("FAIL").expect("second failure");
        assert!(runner.is_in("exhausted"));
        assert!(runner.is_done());
        assert_eq!(runner.context()["attempts"], json!(2));
    }

    #[tokio::test]
    async fn tokio_actor_fires_real_after_timer() {
        let src = r#"
S = state_space("waiting", "timed_out")
chart = machine(
    id = "tokio_timer",
    initial = S.waiting,
    states = {
        S.waiting: state(
            after = after(delay = 20, target = S.timed_out),
        ),
        S.timed_out: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("tokio_timer.star", src, None).expect("compile");
        let actor = ChartActor::spawn(&chart, HostCallbacks::new()).expect("spawn");
        actor.wait_done().await.expect("timer should fire and finish");
        assert!(actor.is_in("timed_out"));
        actor.stop().await;
    }

    #[test]
    fn parallel_on_done_state_in_history_forbid_raise_emit_tags_and_output_all_work() {
        let src = r#"
S = state_space(
    "booting",
    "audio_region",
    "audio_init",
    "audio_ready",
    "video_region",
    "video_init",
    "video_ready",
    "playback",
    "playing",
    "buffering",
    "playback_hist",
    "paused",
    "finished",
)

chart = machine(
    id = "full_harel_showcase",
    initial = S.booting,
    output = {"status": "playback_complete"},
    states = {
        # 1. Parallel fork-join with `state_in(...)` guard + `on_done`!
        S.booting: parallel_state(
            tags = ["loading"],
            on_done = outcome(
                target = S.playback,
                actions = [emit_event(event = "BOOT_READY", payload = {"ok": True})],
            ),
            states = {
                S.audio_region: compound_state(
                    initial = S.audio_init,
                    states = {
                        S.audio_init: state(
                            on = [transition(event = "AUDIO_OK", target = S.audio_ready)],
                        ),
                        S.audio_ready: final_state(),
                    },
                ),
                S.video_region: compound_state(
                    initial = S.video_init,
                    states = {
                        S.video_init: state(
                            on = [
                                # Only allow video to finalize once audio is already ready!
                                transition(
                                    event = "VIDEO_OK",
                                    target = S.video_ready,
                                    guard = state_in(S.audio_ready),
                                ),
                            ],
                        ),
                        S.video_ready: final_state(),
                    },
                ),
            },
        ),
        # 2. Compound state with `shallow_history`, `forbid`, delayed `raise_event`, `cancel_send`!
        S.playback: compound_state(
            initial = S.playing,
            tags = ["active"],
            on = [
                transition(event = "PAUSE", target = S.paused),
                transition(event = "STOP", target = S.finished),
            ],
            states = {
                S.playback_hist: shallow_history(target = S.playing),
                S.playing: state(
                    entry = [log_action("entered_playing")],
                    on = [
                        transition(event = "STALL", target = S.buffering),
                        # Re-entering self-transition triggers `entry` log again!
                        transition(event = "SEEK", target = S.playing, reenter = True),
                    ],
                ),
                S.buffering: state(
                    tags = ["loading"],
                    entry = [
                        raise_event(event = "BUFFER_TIMEOUT", delay = 500, id = "buf_timer"),
                    ],
                    exit = [cancel_send(id = "buf_timer")],
                    on = [
                        # Forbid `STOP` while buffering so parent `playback` doesn't handle it!
                        forbid(event = "STOP"),
                        transition(event = "BUFFERED", target = S.playing),
                        transition(event = "BUFFER_TIMEOUT", target = S.finished),
                    ],
                ),
            },
        ),
        S.paused: state(
            on = [transition(event = "RESUME", target = S.playback_hist)],
        ),
        S.finished: final_state(
            output = {"status": "playback_complete"},
        ),
    },
)
"#;
        let chart = compile_starlark_str("full_harel.star", src, None).expect("compile full DSL");
        let mut runner = ChartSyncRunner::start(&chart, HostCallbacks::new()).expect("start");

        // Parallel boot + tags + `state_in` cross-region guard:
        assert!(runner.has_tag("loading"));
        runner.send("VIDEO_OK").expect("blocked because audio not ready");
        assert!(runner.is_in("video_init"));

        runner.send("AUDIO_OK").expect("audio finishes");
        assert!(runner.is_in("audio_ready"));
        assert!(!runner.is_in("playback"));

        runner.send("VIDEO_OK").expect("both regions final -> parallel on_done fires!");
        assert!(runner.is_in("playing"));
        assert!(runner.has_tag("active"));
        assert!(!runner.has_tag("loading"));
        assert_eq!(
            runner.take_emitted(),
            vec![crate::engine::EmittedEvent {
                event: "BOOT_READY".to_owned(),
                payload: json!({"ok": true}),
            }]
        );
        assert_eq!(runner.take_logs().len(), 1);

        // `reenter = True` on SEEK re-runs `playing`'s entry `log_action`:
        runner.send("SEEK").expect("reenter playing");
        assert_eq!(runner.take_logs().len(), 1);

        // Enter `buffering`: `forbid(event = "STOP")` blocks parent `STOP`,
        // then `PAUSE` -> `RESUME` via `shallow_history` restores `buffering`!
        runner.send("STALL").expect("enter buffering");
        assert!(runner.is_in("buffering"));
        assert!(runner.has_tag("loading"));

        runner.send("STOP").expect("forbidden in buffering");
        assert!(runner.is_in("buffering"));
        assert!(!runner.is_done());

        runner.send("PAUSE").expect("pause exits buffering and cancels buf_timer");
        assert!(runner.is_in("paused"));
        runner.advance_ms(1000.0).expect("cancelled timer must not fire");
        assert!(runner.is_in("paused"));

        runner.send("RESUME").expect("shallow_history restores buffering!");
        assert!(runner.is_in("buffering"));

        // Now let `raise_event(..., delay = 500)` fire!
        runner.advance_ms(500.0).expect("delayed raise BUFFER_TIMEOUT fires");
        assert!(runner.is_in("finished"));
        assert!(runner.is_done());
        assert_eq!(runner.output(), &json!({"status": "playback_complete"}));
    }

    #[tokio::test]
    async fn builtin_http_driver_executes_checkout_http_with_retry_and_webhook() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        let charge_hits = Arc::new(AtomicUsize::new(0));
        let webhook_hits = Arc::new(AtomicUsize::new(0));
        let charge_hits_srv = Arc::clone(&charge_hits);
        let webhook_hits_srv = Arc::clone(&webhook_hits);

        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);

                let (status_line, resp_body) = if req_str.starts_with("POST /v1/charges ") {
                    let hit = charge_hits_srv.fetch_add(1, Ordering::SeqCst);
                    if hit == 0 {
                        // First attempt returns 503 Service Unavailable -> triggers Starlark retry!
                        ("503 Service Unavailable", r#"{"error":"overloaded"}"#)
                    } else {
                        ("200 OK", r#"{"paid":true,"charge_id":"ch_live_99"}"#)
                    }
                } else {
                    webhook_hits_srv.fetch_add(1, Ordering::SeqCst);
                    ("200 OK", r#"{"received":true}"#)
                };

                let http_resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(http_resp.as_bytes()).await;
            }
        });

        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../bins/starness-cli/tests/fixtures/checkout_http.star");
        let mut chart = compile_starlark_file(path, None).expect("checkout_http.star must compile");
        chart.ir.context["api_base"] = json!(format!("http://127.0.0.1:{port}"));

        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn checkout_http");
        actor.wait_done().await.expect("actor should finish");

        assert!(actor.is_in("completed"));
        assert_eq!(actor.output(), json!({"status": "paid_and_notified"}));
        let final_ctx = actor.context().await.expect("final context");
        assert_eq!(final_ctx["charge_id"], json!("ch_live_99"));
        assert_eq!(final_ctx["attempts"], json!(1));
        assert_eq!(charge_hits.load(Ordering::SeqCst), 2);
        assert_eq!(webhook_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn builtin_exec_driver_captures_stdout_and_handles_nonzero_exit() {
        let src = r#"
load("@starness/exec", "invoke_cmd")

Ctx = record(greeting = str, err_msg = str)
S = state_space("step_fail", "step_ok", "done", "failed")

def save_err(ctx: Ctx, event: dict) -> Ctx:
    return Ctx(greeting = ctx.greeting, err_msg = str(event.get("error", "")))

def save_out(ctx: Ctx, event: dict) -> Ctx:
    return Ctx(greeting = event["output"]["stdout"].strip(), err_msg = ctx.err_msg)

chart = machine(
    id = "exec_demo",
    initial = S.step_fail,
    context = Ctx(greeting = "", err_msg = ""),
    states = {
        S.step_fail: state(
            invoke = invoke_cmd(
                cmd = ["sh", "-c", "echo boom >&2; exit 7"],
                on_done = S.failed,
                on_error = outcome(target = S.step_ok, assign = save_err),
            ),
        ),
        S.step_ok: state(
            invoke = invoke_cmd(
                cmd = ["sh", "-c", "printf 'hello-starness'"],
                on_done = outcome(target = S.done, assign = save_out),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("exec_demo.star", src, None).expect("compile exec_demo");
        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn exec_demo");
        actor.wait_done().await.expect("wait done");

        assert!(actor.is_in("done"));
        let ctx = actor.context().await.expect("context");
        assert_eq!(ctx["greeting"], json!("hello-starness"));
        assert!(
            ctx["err_msg"].as_str().unwrap_or("").contains("code 7"),
            "expected exit code 7 in err_msg: {ctx}"
        );
    }

    #[tokio::test]
    async fn claude_and_codex_cli_drivers_execute_in_parallel_state() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("starness_cli_agents_{uniq}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let mock_claude = dir.join("mock_claude.sh");
        std::fs::write(
            &mock_claude,
            "#!/bin/sh\nprompt=$(cat)\nprintf '{\"result\":\"claude_saw:%s\",\"session_id\":\"sess_c1\",\"is_error\":false,\"total_cost_usd\":0.042,\"modelUsage\":{\"claude-opus-5-5[1m]\":{}},\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":500,\"cache_creation_input_tokens\":50,\"output_tokens\":75}}\\n' \"$prompt\"\n",
        )
        .expect("write mock claude");

        let mock_codex = dir.join("mock_codex.sh");
        std::fs::write(
            &mock_codex,
            "#!/bin/sh\nout_file=\"\"\nsaw_json=0\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then out_file=\"$2\"; shift 2; elif [ \"$1\" = \"--json\" ]; then saw_json=1; shift; else shift; fi\ndone\nprompt=$(cat)\nprintf 'codex_saw:%s' \"$prompt\" > \"$out_file\"\nif [ \"$saw_json\" -eq 1 ]; then\n  printf '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1200,\"cached_input_tokens\":800,\"output_tokens\":150}}\\n'\nfi\n",
        )
        .expect("write mock codex");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&mock_claude, perm.clone()).unwrap();
            std::fs::set_permissions(&mock_codex, perm).unwrap();
        }

        let src = format!(
            r#"
load("@starness/agents", "claude_agent", "codex_agent", "invoke_agent")

Ctx = record(claude_out = str, codex_out = str)
S = state_space("reviewing", "c_branch", "c_run", "c_done", "x_branch", "x_run", "x_done", "done", "err")

claude = claude_agent(id = "claude_rev", command = {claude_cmd:?}, permission_mode = "plan")
codex = codex_agent(id = "codex_rev", command = {codex_cmd:?}, sandbox = "read-only")

def save_claude(ctx: Ctx, event: dict) -> Ctx:
    return Ctx(claude_out = event["output"]["text"], codex_out = ctx.codex_out)

def save_codex(ctx: Ctx, event: dict) -> Ctx:
    return Ctx(claude_out = ctx.claude_out, codex_out = event["output"]["text"])

chart = machine(
    id = "parallel_cli_agents",
    initial = S.reviewing,
    context = Ctx(claude_out = "", codex_out = ""),
    states = {{
        S.reviewing: parallel_state(
            on_done = S.done,
            states = {{
                S.c_branch: compound_state(
                    initial = S.c_run,
                    states = {{
                        S.c_run: state(
                            invoke = invoke_agent(
                                agent = claude,
                                prompt = "check-ergonomics",
                                on_done = outcome(target = S.c_done, assign = save_claude),
                                on_error = S.err,
                            ),
                        ),
                        S.c_done: final_state(),
                    }},
                ),
                S.x_branch: compound_state(
                    initial = S.x_run,
                    states = {{
                        S.x_run: state(
                            invoke = invoke_agent(
                                agent = codex,
                                prompt = "check-edge-cases",
                                on_done = outcome(target = S.x_done, assign = save_codex),
                                on_error = S.err,
                            ),
                        ),
                        S.x_done: final_state(),
                    }},
                ),
            }},
        ),
        S.done: final_state(),
        S.err: final_state(),
    }},
)
"#,
            claude_cmd = mock_claude.to_string_lossy(),
            codex_cmd = mock_codex.to_string_lossy(),
        );

        let chart = compile_starlark_str("parallel_cli_agents.star", &src, None).expect("compile");
        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn");
        actor.wait_done().await.expect("wait done");

        let _ = std::fs::remove_dir_all(&dir);

        assert!(actor.is_in("done"));
        let ctx = actor.context().await.expect("context");
        assert_eq!(ctx["claude_out"], json!("claude_saw:check-ergonomics"));
        assert_eq!(ctx["codex_out"], json!("codex_saw:check-edge-cases"));
        let usage = actor.usage_report();
        assert_eq!(usage.totals.calls, 2);
        // Claude (inclusive_in=100+500+50=650, out=75, cache_read=500, cache_write=50)
        // + Codex (in=1200, out=150, cache_read=800)
        assert_eq!(usage.totals.tokens.input_tokens, 1850);
        assert_eq!(usage.totals.tokens.output_tokens, 225);
        assert_eq!(usage.totals.tokens.cache_read_tokens, Some(1300));
        assert_eq!(usage.totals.tokens.cache_write_tokens, Some(50));
        assert_eq!(usage.totals.tokens.total_tokens, 2075);
    }

    #[tokio::test]
    async fn agy_read_only_cli_driver_maps_structured_output_to_artifact_or_error() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("starness_agy_cli_{uniq}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let mock_agy = dir.join("mock_agy.sh");
        let args_log = dir.join("args.log");
        std::fs::write(
            &mock_agy,
            format!(
                "#!/bin/sh\nfor a; do printf '%s\\n' \"$a\" >> {log:?}; last=\"$a\"; done\ncase \"$last\" in\n  *ok*) printf '{{\"conversation_id\":\"c1\",\"status\":\"SUCCESS\",\"response\":\"done\",\"structured_output\":{{\"position\":\"pg\",\"confidence\":0.9}},\"usage\":{{\"input_tokens\":100,\"output_tokens\":20,\"thinking_tokens\":5,\"total_tokens\":120}}}}\\n' ;;\n  *garbage*) printf '{{not json\\n' ;;\n  *errstatus*) printf '{{\"status\":\"ERROR\",\"error\":\"quota exhausted\",\"response\":\"\"}}\\n' ;;\n  *partial*) printf '{{\"status\":\"SUCCESS\",\"response\":\"\",\"structured_output\":{{\"position\":\"pg\"}}}}\\n' ;;\nesac\n",
                log = args_log.to_string_lossy(),
            ),
        )
        .expect("write mock agy");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&mock_agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let src = format!(
            r#"
load("@starness/acp", "ArtifactMode", "agy_agent", "artifact", "artifact_tool", "invoke_agent")

Opinion = record(position = str, confidence = float)
Ctx = record(out = field(dict[str, str], {{}}))
S = state_space("council", "done")

def member(mode: str):
    return invoke_agent(
        agent = agy_agent(id = mode, command = {agy:?}, sandbox = "read-only"),
        prompt = "case " + mode,
        tools = [artifact_tool("submit_opinion", schema = Opinion, mode = ArtifactMode.once, required = True)],
        on_done = outcome(assign = lambda ctx, ev: update(ctx, out = dict(ctx.out, **{{mode: artifact(ev, "submit_opinion", Opinion).position}}))),
        on_error = outcome(assign = lambda ctx, ev: update(ctx, out = dict(ctx.out, **{{mode: "ERR " + str(ev.get("error", ""))}}))),
    )

chart = statechart(
    id = "agy_cli",
    initial = S.council,
    context = Ctx(),
    states = {{
        S.council: parallel_state(
            branches = {{m: member(m) for m in ["ok", "garbage", "errstatus", "partial"]}},
            on_done = S.done,
        ),
        S.done: final_state(),
    }},
)
"#,
            agy = mock_agy.to_string_lossy(),
        );

        let chart = compile_starlark_str("agy_cli.star", &src, None).expect("compile");
        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn");
        actor.wait_done().await.expect("wait done");
        let args = std::fs::read_to_string(&args_log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(actor.is_in("done"));
        let ctx = actor.context().await.expect("context");
        let out = |k: &str| ctx["out"][k].as_str().unwrap_or("").to_owned();
        assert_eq!(out("ok"), "pg");
        assert!(out("garbage").contains("did not print a JSON result"), "{ctx}");
        assert!(out("errstatus").contains("status `ERROR`: quota exhausted"), "{ctx}");
        assert!(out("partial").contains("Validation failed for `submit_opinion`"), "{ctx}");

        for expected in [
            "--sandbox",
            "--disable-slash-commands",
            r#"{"permissions":{"deny":["write_file(*)","command(*)","mcp(*)"]}}"#,
            "--json-schema",
            "-p=case ok",
        ] {
            assert!(args.lines().any(|l| l == expected), "missing `{expected}` in agy args:\n{args}");
        }
        assert!(!args.lines().any(|l| l == "acp"), "read-only agy must not use `agy acp`");
        assert_eq!(actor.usage_report().totals.tokens.total_tokens, 120);
    }

    // ---------------------------------------------------------------------------------------
    // Trace stream
    // ---------------------------------------------------------------------------------------

    fn assert_contiguous(records: &[TraceRecord]) {
        for (i, r) in records.iter().enumerate() {
            assert_eq!(r.seq, i as u64 + 1, "gap or reorder at index {i}: {records:#?}");
        }
    }

    #[test]
    fn sync_runner_trace_records_started_and_every_transition_in_order() {
        let chart = load_order_workflow();
        let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");
        let mut rx = runner.subscribe_traces();

        runner
            .send_with_payload("APPROVED", json!({"amount": 250}))
            .expect("APPROVED");
        runner.send("CHARGE_ERR").expect("CHARGE_ERR");

        let records = rx.drain();
        assert_contiguous(&records);
        assert_eq!(records.len(), 3, "{records:#?}");

        match &records[0].event {
            TraceEvent::Started { states, context, .. } => {
                assert_eq!(states, &vec!["validating".to_owned()]);
                assert_eq!(context["attempts"], json!(0));
            }
            other => panic!("expected Started, got {other:?}"),
        }
        match &records[1].event {
            TraceEvent::Transition { event, from, to, actions, .. } => {
                assert_eq!(event.event_type, "APPROVED");
                assert_eq!(event.payload["amount"], json!(250));
                assert_eq!(from, &vec!["validating".to_owned()]);
                assert_eq!(to, &vec!["processing.charging".to_owned()]);
                assert!(actions.contains(&"CHARGE_CARD".to_owned()), "{actions:?}");
            }
            other => panic!("expected Transition, got {other:?}"),
        }
        match &records[2].event {
            TraceEvent::Transition { from, to, actions, context, status, .. } => {
                assert_eq!(from, &vec!["processing.charging".to_owned()]);
                assert_eq!(to, &vec!["failed".to_owned()]);
                // Starlark reducer slot names are mapped back to their function names.
                assert!(
                    actions.contains(&"assign increment_attempts".to_owned()),
                    "{actions:?}"
                );
                assert_eq!(context["attempts"], json!(1));
                assert_eq!(status, "done");
            }
            other => panic!("expected Transition, got {other:?}"),
        }

        let line = records[2].to_json_line();
        let parsed: Value = serde_json::from_str(&line).expect("valid JSON line");
        assert_eq!(parsed["kind"], json!("transition"));
        assert_eq!(parsed["seq"], json!(3));
        assert_eq!(parsed["machine"], json!("order_workflow"));
        assert_eq!(parsed["event"]["type"], json!("CHARGE_ERR"));
    }

    #[test]
    fn late_subscriber_gets_full_history_then_live_records() {
        let chart = load_order_workflow();
        let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");
        runner
            .send_with_payload("APPROVED", json!({"amount": 250}))
            .expect("APPROVED");

        // Attach after two records already happened.
        let mut late = runner.subscribe_traces();
        runner.send("CHARGE_OK").expect("CHARGE_OK");

        let records = late.drain();
        assert_contiguous(&records);
        assert_eq!(records.len(), 3);
        assert!(matches!(records[0].event, TraceEvent::Started { .. }));
        assert!(matches!(
            &records[2].event,
            TraceEvent::Transition { to, .. } if to == &vec!["fulfilled".to_owned()]
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_subscriber_on_another_thread_receives_every_transition() {
        let src = r#"
S = state_space("counting", "done")

def bump(ctx: dict, event: dict) -> dict:
    next_ctx = dict(ctx)
    next_ctx["n"] = ctx["n"] + 1
    return next_ctx

chart = machine(
    id = "burst",
    initial = S.counting,
    context = {"n": 0},
    states = {
        S.counting: state(
            on = [
                internal_transition(event = "TICK", assign = bump),
                transition(event = "FINISH", target = S.done),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
        const TICKS: usize = 200;
        let chart = compile_starlark_str("burst.star", src, None).expect("compile");
        let actor = StarnessActor::spawn(&chart, HostCallbacks::new()).expect("spawn");
        let mut rx = actor.subscribe_traces();

        // Deliberately slow consumer on a plain OS thread.
        let consumer = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(record) = rx.blocking_recv() {
                std::thread::sleep(std::time::Duration::from_micros(300));
                seen.push(record);
            }
            seen
        });

        for _ in 0..TICKS {
            actor.send("TICK").await.expect("TICK");
        }
        actor.send("FINISH").await.expect("FINISH");
        actor.wait_done().await.expect("done");
        actor.stop().await;
        actor.trace_hub().close();

        let seen = tokio::task::spawn_blocking(move || consumer.join().expect("consumer thread"))
            .await
            .expect("join");
        assert_contiguous(&seen);

        let transitions: Vec<_> = seen
            .iter()
            .filter_map(|r| match &r.event {
                TraceEvent::Transition { event, context, .. } => {
                    Some((event.event_type.clone(), context["n"].clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(transitions.len(), TICKS + 1, "every transition must arrive");
        for (i, (ty, n)) in transitions.iter().take(TICKS).enumerate() {
            assert_eq!(ty, "TICK");
            assert_eq!(n, &json!(i + 1), "context snapshot per step");
        }
        assert_eq!(transitions[TICKS].0, "FINISH");
    }

    #[tokio::test]
    async fn exec_service_streams_stdout_and_stderr_progress_with_lifecycle() {
        let src = r#"
load("@starness/exec", "invoke_cmd")

S = state_space("building", "ok", "failed")

chart = machine(
    id = "build",
    initial = S.building,
    states = {
        S.building: state(
            invoke = invoke_cmd(
                id = "compile",
                cmd = ["sh", "-c", "echo one; echo two >&2; echo three"],
                on_done = S.ok,
                on_error = S.failed,
            ),
        ),
        S.ok: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("build.star", src, None).expect("compile");
        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn");
        actor.wait_done().await.expect("done");
        assert!(actor.is_in("ok"));
        actor.stop().await;

        let records = actor.trace_hub().history();
        assert_contiguous(&records);

        let started = records
            .iter()
            .find_map(|r| match &r.event {
                TraceEvent::ServiceStarted { invoke_id, state, input, .. } => {
                    Some((invoke_id.clone(), state.clone(), input.clone()))
                }
                _ => None,
            })
            .expect("service_started");
        assert_eq!(started.0, "compile");
        assert_eq!(started.1, "building");
        assert_eq!(started.2["cmd"][0], json!("sh"), "unwrapped input: {}", started.2);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for r in &records {
            if let TraceEvent::ServiceProgress { invoke_id, stream, chunk, .. } = &r.event {
                assert_eq!(invoke_id, "compile");
                match stream {
                    ProgressKind::Stdout => stdout.push(chunk.clone()),
                    ProgressKind::Stderr => stderr.push(chunk.clone()),
                    other => panic!("unexpected stream {other:?}"),
                }
            }
        }
        assert_eq!(stdout, vec!["one", "three"]);
        assert_eq!(stderr, vec!["two"]);

        let finished = records
            .iter()
            .find_map(|r| match &r.event {
                TraceEvent::ServiceFinished { ok, output, .. } => Some((*ok, output.clone())),
                _ => None,
            })
            .expect("service_finished");
        assert!(finished.0);
        assert_eq!(finished.1.expect("output")["stdout"], json!("one\nthree\n"));

        // The completion transition follows the service's progress.
        let finish_seq = records
            .iter()
            .find(|r| matches!(r.event, TraceEvent::ServiceFinished { .. }))
            .map(|r| r.seq)
            .expect("finish seq");
        let done_transition = records
            .iter()
            .find(|r| matches!(&r.event, TraceEvent::Transition { to, .. } if to == &vec!["ok".to_owned()]))
            .expect("transition to ok");
        assert!(done_transition.seq > finish_seq);
    }

    #[tokio::test]
    async fn custom_async_service_can_report_progress_and_failures_are_traced() {
        let src = r#"
S = state_space("working", "ok", "failed")
chart = machine(
    id = "custom",
    initial = S.working,
    states = {
        S.working: state(
            invoke = invoke(src = "JOB", input = {"n": 2}, on_done = S.ok, on_error = S.failed),
        ),
        S.ok: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("custom.star", src, None).expect("compile");
        let callbacks = HostCallbacks::new().on_async_service("JOB", |exec, _ctx, input| async move {
            for i in 0..input["n"].as_u64().unwrap_or(0) {
                exec.report_progress(ProgressKind::Log, format!("step {i}"));
            }
            anyhow::bail!("job exploded")
        });
        let actor = StarnessActor::spawn(&chart, callbacks).expect("spawn");
        actor.wait_done().await.expect("done");
        assert!(actor.is_in("failed"));
        actor.stop().await;

        let records = actor.trace_hub().history();
        let progress: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.event {
                TraceEvent::ServiceProgress { invoke_id, state, chunk, .. } => {
                    Some((invoke_id.clone(), state.clone(), chunk.clone()))
                }
                _ => None,
            })
            .collect();
        // Unnamed invokes are identified by their owning state.
        assert_eq!(
            progress,
            vec![
                ("working".to_owned(), "working".to_owned(), "step 0".to_owned()),
                ("working".to_owned(), "working".to_owned(), "step 1".to_owned()),
            ]
        );
        let failure = records
            .iter()
            .find_map(|r| match &r.event {
                TraceEvent::ServiceFinished { ok: false, error, .. } => error.clone(),
                _ => None,
            })
            .expect("failed service_finished");
        assert!(failure.contains("job exploded"), "{failure}");
        assert!(matches!(records.last().map(|r| &r.event), Some(TraceEvent::Stopped { .. })));
    }

    #[tokio::test]
    async fn acp_turn_mcp_tools_read_context_repair_invalid_artifact_and_record_modes() {
        // Mock ACP v1 agent subprocess that launches the `mcpServers[0]` stdio MCP bridge
        // provided in `session/new`, calls `tools/list` + `tools/call` (`read_tool`, invalid
        // `artifact_tool` -> self-repair -> `replace`, `append`, and `once`), and completes turn.
        let mock_acp_agent_py = r#"
import json, os, subprocess, sys

def send_acp(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def mcp_rpc(proc, req_id, method, params=None):
    msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
    if params is not None:
        msg["params"] = params
    proc.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
    proc.stdin.flush()
    line = proc.stdout.readline().decode("utf-8")
    return json.loads(line)

mcp_proc = None
for raw in sys.stdin:
    req = json.loads(raw)
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif m == "session/new":
        servers = req["params"]["mcpServers"]
        assert len(servers) == 1, f"expected 1 mcpServer, got {servers}"
        srv = servers[0]
        assert "--token" not in srv["args"], f"token leaked into args: {srv}"
        bridge_env = os.environ.copy()
        for entry in srv.get("env", []):
            bridge_env[entry["name"]] = entry["value"]
        mcp_proc = subprocess.Popen(
            [srv["command"]] + srv["args"],
            env=bridge_env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )
        init_res = mcp_rpc(mcp_proc, 1, "initialize", {"protocolVersion": "2024-11-05"})
        assert init_res["result"]["serverInfo"]["name"] == "starness"
        mcp_proc.stdin.write((json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n").encode("utf-8"))
        mcp_proc.stdin.flush()
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess-mcp-1"}})
    elif m == "session/prompt":
        tools_res = mcp_rpc(mcp_proc, 2, "tools/list")
        names = [t["name"] for t in tools_res["result"]["tools"]]
        assert names == ["get_failure_context", "submit_plan", "report_finding", "seal_turn"], f"tools={names}"

        # 1. Call parameterized read_tool
        read_res = mcp_rpc(mcp_proc, 3, "tools/call", {
            "name": "get_failure_context",
            "arguments": {"section": "tests"}
        })
        assert read_res["result"]["isError"] is False, read_res
        read_payload = json.loads(read_res["result"]["content"][0]["text"])
        assert read_payload == {"section": "tests", "errors": "assertion failed on line 42", "attempt": 1}

        # 2. Call submit_plan with empty steps -> rejected by Starlark validator (`isError: true`)
        bad_plan = mcp_rpc(mcp_proc, 4, "tools/call", {
            "name": "submit_plan",
            "arguments": {"summary": "Empty plan", "steps": []}
        })
        assert bad_plan["result"]["isError"] is True
        assert "at least one step" in bad_plan["result"]["content"][0]["text"]

        # 3. Call submit_plan with wrong field type -> rejected by Starlark Record constructor
        bad_type = mcp_rpc(mcp_proc, 5, "tools/call", {
            "name": "submit_plan",
            "arguments": {"summary": "Wrong type", "steps": "not-a-list"}
        })
        assert bad_type["result"]["isError"] is True

        # 4. Call submit_plan with valid v1, then revise with v2 (`mode = "replace"` -> v2 wins, default `risk` filled)
        ok_v1 = mcp_rpc(mcp_proc, 6, "tools/call", {
            "name": "submit_plan",
            "arguments": {"summary": "Draft v1", "steps": ["step 1"]}
        })
        assert ok_v1["result"]["isError"] is False, ok_v1
        ok_v2 = mcp_rpc(mcp_proc, 7, "tools/call", {
            "name": "submit_plan",
            "arguments": {"summary": "Final v2", "steps": ["fix line 42", "rerun cargo test"]}
        })
        assert ok_v2["result"]["isError"] is False, ok_v2

        # 5. Call report_finding twice (`mode = "append"`)
        f1 = mcp_rpc(mcp_proc, 8, "tools/call", {
            "name": "report_finding",
            "arguments": {"severity": "HIGH", "message": "off-by-one"}
        })
        f2 = mcp_rpc(mcp_proc, 9, "tools/call", {
            "name": "report_finding",
            "arguments": {"severity": "LOW", "message": "missing doc comment"}
        })
        assert f1["result"]["isError"] is False and f2["result"]["isError"] is False

        # 6. Call seal_turn twice (`mode = "once"` -> second call rejected, first preserved)
        s1 = mcp_rpc(mcp_proc, 10, "tools/call", {
            "name": "seal_turn",
            "arguments": {"signature": "sig-first"}
        })
        s2 = mcp_rpc(mcp_proc, 11, "tools/call", {
            "name": "seal_turn",
            "arguments": {"signature": "sig-second"}
        })
        assert s1["result"]["isError"] is False
        assert s2["result"]["isError"] is True

        mcp_proc.stdin.close()
        mcp_proc.wait(timeout=5)

        send_acp({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Plan submitted."}}}
        })
        send_acp({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 900,
                    "outputTokens": 120,
                    "cachedReadTokens": 400,
                    "thoughtTokens": 30,
                    "totalTokens": 1050
                }
            }
        })
        break
"#;

        let src = format!(
            r#"
load("@starness/acp", "ArtifactMode", "acp_agent", "artifact_tool", "invoke_agent", "read_tool")

Severity = enum("LOW", "HIGH")

Ctx = record(
    test_errors = str,
    attempt = int,
    plan_summary = str,
    step_count = int,
    plan_risk = str,
    finding_count = int,
    seal_sig = str,
)

Query = record(section = str)

Plan = record(
    summary = str,
    steps = list[str],
    risk = field(str, "low"),
)

Finding = record(
    severity = Severity,
    message = str,
)

Seal = record(signature = str)

def read_ctx(ctx: Ctx, q: Query) -> dict:
    return {{
        "section": q.section,
        "errors": ctx.test_errors,
        "attempt": ctx.attempt,
    }}

def validate_plan(ctx: Ctx, plan: Plan) -> str | None:
    if len(plan.steps) == 0:
        return "Plan must contain at least one step"
    return None

def has_two_steps(ctx: Ctx, event: dict) -> bool:
    plan = event.get("output", {{}}).get("artifacts", {{}}).get("submit_plan", {{}})
    return len(plan.get("steps", [])) == 2

def save_turn_artifacts(ctx: Ctx, event: dict) -> Ctx:
    artifacts = event.get("output", {{}}).get("artifacts", {{}})
    plan = artifacts["submit_plan"]
    findings = artifacts["report_finding"]
    seal = artifacts["seal_turn"]
    return Ctx(
        test_errors = ctx.test_errors,
        attempt = ctx.attempt,
        plan_summary = plan["summary"],
        step_count = len(plan["steps"]),
        plan_risk = plan["risk"],
        finding_count = len(findings),
        seal_sig = seal["signature"],
    )

planner = acp_agent(
    id = "planner",
    command = "python3",
    args = ["-u", "-c", {py_script}],
)

S = state_space("planning", "done", "failed")

chart = machine(
    id = "mcp_turn_test",
    initial = S.planning,
    context = Ctx(
        test_errors = "assertion failed on line 42",
        attempt = 1,
        plan_summary = "",
        step_count = 0,
        plan_risk = "",
        finding_count = 0,
        seal_sig = "",
    ),
    states = {{
        S.planning: state(
            invoke = invoke_agent(
                agent = planner,
                prompt = "Create and submit plan",
                tools = [
                    read_tool(
                        "get_failure_context",
                        description = "Read failure details",
                        schema = Query,
                        handler = read_ctx,
                    ),
                    artifact_tool(
                        "submit_plan",
                        description = "Submit implementation plan",
                        schema = Plan,
                        mode = ArtifactMode.replace,
                        required = True,
                        validate = validate_plan,
                    ),
                    artifact_tool(
                        "report_finding",
                        description = "Append finding",
                        schema = Finding,
                        mode = ArtifactMode.append,
                        required = False,
                    ),
                    artifact_tool(
                        "seal_turn",
                        description = "Seal the turn once",
                        schema = Seal,
                        mode = ArtifactMode.once,
                        required = True,
                    ),
                ],
                on_done = [
                    outcome(target = S.done, guard = has_two_steps, assign = save_turn_artifacts),
                    outcome(target = S.failed),
                ],
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    }},
)
"#,
            py_script = serde_json::to_string(mock_acp_agent_py).unwrap(),
        );

        let chart = compile_starlark_str("mcp_turn_test.star", &src, None).expect("compile");
        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn");
        actor.wait_done().await.expect("wait_done");
        let final_ctx = actor.context().await.expect("context");
        assert!(
            actor.is_in("done"),
            "expected `done`, active={:?}, ctx={final_ctx}",
            actor.active_states(),
        );
        assert_eq!(final_ctx["plan_summary"], json!("Final v2"));
        assert_eq!(final_ctx["step_count"], json!(2));
        assert_eq!(final_ctx["plan_risk"], json!("low"));
        assert_eq!(final_ctx["finding_count"], json!(2));
        assert_eq!(final_ctx["seal_sig"], json!("sig-first"));

        let usage = actor.usage_report();
        assert_eq!(usage.totals.calls, 1);
        assert_eq!(usage.totals.tokens.input_tokens, 900);
        assert_eq!(usage.totals.tokens.output_tokens, 120);
        assert_eq!(usage.totals.tokens.cache_read_tokens, Some(400));
        assert_eq!(usage.totals.tokens.reasoning_tokens, Some(30));
        assert_eq!(usage.totals.tokens.total_tokens, 1050);

        actor.stop().await;
        let records = actor.trace_hub().history();
        let artifact_chunks: Vec<Value> = records
            .iter()
            .filter_map(|r| match &r.event {
                TraceEvent::ServiceProgress {
                    stream: ProgressKind::Artifact,
                    chunk,
                    ..
                } => Some(serde_json::from_str(chunk).expect("artifact progress JSON")),
                _ => None,
            })
            .collect();
        // 2 valid submit_plan calls + 2 report_finding calls + 1 valid seal_turn call = 5 artifact events!
        assert_eq!(artifact_chunks.len(), 5, "artifact_chunks={artifact_chunks:?}");
    }

    #[tokio::test]
    async fn acp_turn_missing_required_artifact_routes_to_on_error() {
        let silent_acp_agent_py = r#"
import json, sys
def send_acp(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    req = json.loads(raw)
    m, rid = req.get("method"), req.get("id")
    if m == "initialize":
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif m == "session/new":
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess-2"}})
    elif m == "session/prompt":
        # Finishes turn WITHOUT calling required `submit_plan`!
        send_acp({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 900,
                    "outputTokens": 120,
                    "cachedReadTokens": 400,
                    "thoughtTokens": 30,
                    "totalTokens": 1050
                }
            }
        })
        break
"#;

        let src = format!(
            r#"
load("@starness/acp", "acp_agent", "artifact_tool", "invoke_agent")

Ctx = record(err = str)
Plan = record(summary = str)

def record_err(ctx: Ctx, event: dict) -> Ctx:
    return Ctx(err = str(event.get("error", "")))

planner = acp_agent(
    id = "planner",
    command = "python3",
    args = ["-u", "-c", {py_script}],
)

S = state_space("planning", "done", "escalated")

chart = machine(
    id = "missing_artifact",
    initial = S.planning,
    context = Ctx(err = ""),
    states = {{
        S.planning: state(
            invoke = invoke_agent(
                agent = planner,
                prompt = "Submit plan",
                tools = [
                    artifact_tool("submit_plan", schema = Plan, required = True),
                ],
                on_done = S.done,
                on_error = outcome(target = S.escalated, assign = record_err),
            ),
        ),
        S.done: final_state(),
        S.escalated: final_state(),
    }},
)
"#,
            py_script = serde_json::to_string(silent_acp_agent_py).unwrap(),
        );

        let chart = compile_starlark_str("missing_artifact.star", &src, None).expect("compile");
        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn");
        actor.wait_done().await.expect("wait_done");
        assert!(actor.is_in("escalated"));
        let final_ctx = actor.context().await.expect("context");
        let err_msg = final_ctx["err"].as_str().unwrap_or("").to_owned();
        assert!(
            err_msg.contains("submit_plan"),
            "expected missing `submit_plan` error in context, got: {err_msg}"
        );
        actor.stop().await;
    }

    #[test]
    fn nested_record_fields_in_machine_context_roundtrip_across_transitions_and_guards() {
        let src = r##"
PlanArtifact = record(
    markdown = str,
    files_to_modify = field(list[str], []),
)

ReviewVerdict = record(
    approved = bool,
    notes = str,
)

Finding = record(
    severity = str,
    message = str,
)

PipelineCtx = record(
    task = str,
    plan = field(PlanArtifact | None, None),
    agent1_review = field(ReviewVerdict | None, None),
    agent2_review = field(ReviewVerdict | None, None),
    agent2_findings = field(list[Finding], []),
)

def store_plan(ctx: PipelineCtx, event: dict) -> PipelineCtx:
    return PipelineCtx(
        task = ctx.task,
        plan = PlanArtifact(markdown = "# Plan\n- Update src/lib.rs", files_to_modify = ["src/lib.rs"]),
        agent1_review = None,
        agent2_review = None,
        agent2_findings = [],
    )

def store_reviews(ctx: PipelineCtx, event: dict) -> PipelineCtx:
    # Verify dot-access on nested `ctx.plan` works after JSON roundtrip!
    note = "Reviewed: " + (ctx.plan.markdown.splitlines()[0] if ctx.plan != None else "")
    return PipelineCtx(
        task = ctx.task,
        plan = ctx.plan,
        agent1_review = ReviewVerdict(approved = True, notes = note),
        agent2_review = ReviewVerdict(approved = True, notes = "LGTM"),
        agent2_findings = [Finding(severity = "LOW", message = "nit")],
    )

def both_approved(ctx: PipelineCtx, event: dict) -> bool:
    return (
        ctx.agent1_review != None
        and ctx.agent1_review.approved
        and ctx.agent2_review != None
        and ctx.agent2_review.approved
        and len(ctx.agent2_findings) == 1
        and ctx.agent2_findings[0].severity == "LOW"
    )

S = state_space("planning", "reviewing", "implementing", "rejected")

chart = machine(
    id = "nested_records",
    initial = S.planning,
    context = PipelineCtx(task = "demo"),
    states = {
        S.planning: state(
            on = [transition(event = "PLAN_READY", target = S.reviewing, assign = store_plan)],
        ),
        S.reviewing: state(
            on = [
                internal_transition(event = "REVIEWS_IN", assign = store_reviews),
                transition(event = "DECIDE", target = S.implementing, guard = both_approved),
                transition(event = "DECIDE", target = S.rejected),
            ],
        ),
        S.implementing: final_state(),
        S.rejected: final_state(),
    },
)
"##;
        let chart = compile_starlark_str("nested_records.star", src, None).expect("compile");
        let mut runner =
            StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("runner");
        runner.send("PLAN_READY").expect("PLAN_READY");
        runner.send("REVIEWS_IN").expect("REVIEWS_IN");
        runner.send("DECIDE").expect("DECIDE");
        assert!(runner.is_in("implementing"));
        assert_eq!(
            runner.context()["agent1_review"]["notes"],
            json!("Reviewed: # Plan")
        );
    }

    #[tokio::test]
    async fn invoke_agent_state_context_and_update_and_artifact_helpers_work_end_to_end() {
        let mock_agent_py = r#"
import json, os, subprocess, sys

def send_acp(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def mcp_rpc(proc, req_id, method, params=None):
    msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
    if params is not None:
        msg["params"] = params
    proc.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
    proc.stdin.flush()
    return json.loads(proc.stdout.readline().decode("utf-8"))

mcp_proc = None
for raw in sys.stdin:
    req = json.loads(raw)
    m, rid = req.get("method"), req.get("id")
    if m == "initialize":
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif m == "session/new":
        srv = req["params"]["mcpServers"][0]
        assert "--token" not in srv["args"], f"token leaked into args: {srv}"
        bridge_env = os.environ.copy()
        for entry in srv.get("env", []):
            bridge_env[entry["name"]] = entry["value"]
        mcp_proc = subprocess.Popen([srv["command"]] + srv["args"], env=bridge_env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        mcp_rpc(mcp_proc, 1, "initialize", {"protocolVersion": "2024-11-05"})
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "ctx-sess-1"}})
    elif m == "session/prompt":
        blocks = req["params"]["prompt"]
        assert len(blocks) == 2, f"expected [<context>, prompt], got {blocks}"
        assert "<context>" in blocks[0]["text"] and "oauth-pkce" in blocks[0]["text"], blocks
        res = mcp_rpc(mcp_proc, 2, "tools/call", {
            "name": "submit_review",
            "arguments": {"approved": True, "notes": "Verified from pushed context"}
        })
        assert res["result"]["isError"] is False, res
        f_res = mcp_rpc(mcp_proc, 3, "tools/call", {
            "name": "report_finding",
            "arguments": {"severity": "LOW", "message": "minor style note"}
        })
        assert f_res["result"]["isError"] is False, f_res
        mcp_proc.stdin.close()
        mcp_proc.wait(timeout=5)
        send_acp({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 900,
                    "outputTokens": 120,
                    "cachedReadTokens": 400,
                    "thoughtTokens": 30,
                    "totalTokens": 1050
                }
            }
        })
        break
"#;

        let src = format!(
            r#"
load("@starness/agents", "ArtifactMode", "acp_agent", "artifact", "artifact_list", "artifact_tool", "invoke_agent")

ReviewVerdict = record(approved = bool, notes = str)
Finding = record(severity = str, message = str)

PipelineCtx = record(
    task = str,
    unchanged_counter = field(int, 42),
    agent1_review = field(ReviewVerdict | None, None),
    findings = field(list[Finding], []),
)

def select_ctx(ctx: PipelineCtx) -> dict:
    return {{"task": ctx.task}}

def save_review(ctx: PipelineCtx, event: dict) -> PipelineCtx:
    return update(
        ctx,
        agent1_review = artifact(event, "submit_review", ReviewVerdict),
        findings = artifact_list(event, "report_finding", Finding),
    )

def is_approved(ctx: PipelineCtx, event: dict) -> bool:
    return ctx.agent1_review != None and ctx.agent1_review.approved

agent1 = acp_agent(
    id = "agent1",
    command = "python3",
    args = ["-u", "-c", {py_script}],
)

S = state_space("reviewing", "done", "rejected")

chart = machine(
    id = "ctx_and_update",
    initial = S.reviewing,
    context = PipelineCtx(task = "oauth-pkce"),
    states = {{
        S.reviewing: state(
            invoke = invoke_agent(
                agent = agent1,
                context = select_ctx,
                prompt = "Review the task in `<context>`.",
                tools = [
                    artifact_tool("submit_review", schema = ReviewVerdict),
                    artifact_tool("report_finding", schema = Finding, mode = ArtifactMode.append, required = False),
                ],
                on_done = outcome(target = S.done, assign = save_review),
                on_error = S.rejected,
            ),
        ),
        S.done: final_state(),
        S.rejected: final_state(),
    }},
)
"#,
            py_script = serde_json::to_string(mock_agent_py).unwrap(),
        );

        let chart = compile_starlark_str("ctx_and_update.star", &src, None).expect("compile");
        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn");
        actor.wait_done().await.expect("wait_done");
        assert!(actor.is_in("done"));
        let final_ctx = actor.context().await.expect("context");
        assert_eq!(final_ctx["unchanged_counter"], json!(42));
        assert_eq!(
            final_ctx["agent1_review"]["notes"],
            json!("Verified from pushed context")
        );
        assert_eq!(final_ctx["findings"][0]["severity"], json!("LOW"));
        actor.stop().await;
    }

    #[tokio::test]
    async fn builtin_mcp_client_driver_calls_stdio_and_streamable_http_servers_and_handles_is_error() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // 1. Mock Streamable HTTP MCP server returning `Mcp-Session-Id` on `initialize`
        //    and an SSE (`text/event-stream`) `tools/call` response!
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http mcp");
        let http_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (rh, mut wh) = stream.into_split();
                    let mut reader = BufReader::new(rh);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut content_len = 0usize;
                    let mut session_hdr = String::new();
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let t = line.trim();
                        if t.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = t.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k.trim().eq_ignore_ascii_case("mcp-session-id") {
                                session_hdr = v.trim().to_owned();
                            }
                        }
                    }
                    if req_line.starts_with("GET ") {
                        let _ = wh
                            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    if req_line.starts_with("DELETE ") {
                        let _ = wh
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let mut body = vec![0_u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body).await;
                    }
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let req_id = req.get("id").cloned().unwrap_or(json!(1));
                    if method == "initialize" {
                        let b = json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "protocolVersion": "2025-03-26",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "mock-http-mcp", "version": "1.0"}
                            }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-http-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                            b.len()
                        );
                        let _ = wh.write_all(resp.as_bytes()).await;
                    } else if method == "notifications/initialized" {
                        let _ = wh
                            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if method == "tools/call" {
                        assert_eq!(session_hdr, "sess-http-42", "expected Mcp-Session-Id propagated");
                        let pr_url = req["params"]["arguments"]["pr_url"].as_str().unwrap_or("");
                        let rpc = json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "content": [{"type": "text", "text": json!({"ticket": "LIN-99", "linked": pr_url}).to_string()}],
                                "isError": false
                            }
                        });
                        let sse = format!("event: message\ndata: {rpc}\n\n");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                            sse.len()
                        );
                        let _ = wh.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        // 2. Mock STDIO MCP server in Python (`create_pr` succeeds with JSON text; `bad_tool` returns `isError: true`)
        let stdio_mcp_py = r#"
import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock-gh", "version": "1.0"}}}) + "\n")
        sys.stdout.flush()
    elif m == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments", {})
        if name == "create_pr":
            payload = {"url": "https://github.com/" + args["repo"] + "/pull/7"}
            res = {"content": [{"type": "text", "text": json.dumps(payload)}], "isError": False}
        else:
            res = {"content": [{"type": "text", "text": "rate limit exceeded"}], "isError": True}
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": res}) + "\n")
        sys.stdout.flush()
"#;

        let src = format!(
            r#"
load("@starness/mcp", "invoke_mcp", "mcp_http_server", "mcp_stdio_server")

Ctx = record(
    repo = str,
    pr_url = field(str, ""),
    ticket = field(str, ""),
    err_msg = field(str, ""),
)

gh = mcp_stdio_server(
    id = "gh",
    command = "python3",
    args = ["-u", "-c", {py_script}],
)

linear = mcp_http_server(
    id = "linear",
    url = "http://127.0.0.1:{http_port}/mcp",
)

S = state_space("failing_call", "creating_pr", "linking_ticket", "done", "failed")

chart = machine(
    id = "mcp_e2e",
    initial = S.failing_call,
    context = Ctx(repo = "floodfx/starness"),
    states = {{
        S.failing_call: state(
            invoke = invoke_mcp(
                server = gh,
                tool = "bad_tool",
                on_done = S.failed,
                on_error = outcome(
                    target = S.creating_pr,
                    assign = lambda ctx, ev: update(ctx, err_msg = str(ev.get("error", ""))),
                ),
            ),
        ),
        S.creating_pr: state(
            invoke = invoke_mcp(
                server = gh,
                tool = "create_pr",
                arguments = lambda ctx: {{"repo": ctx.repo}},
                on_done = outcome(
                    target = S.linking_ticket,
                    assign = lambda ctx, ev: update(ctx, pr_url = str(ev["output"]["data"]["url"])),
                ),
                on_error = S.failed,
            ),
        ),
        S.linking_ticket: state(
            invoke = invoke_mcp(
                server = linear,
                tool = "link_pr",
                arguments = lambda ctx: {{"pr_url": ctx.pr_url}},
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, ticket = str(ev["output"]["data"]["ticket"])),
                ),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    }},
)
"#,
            py_script = serde_json::to_string(stdio_mcp_py).unwrap(),
        );

        let chart = compile_starlark_str("mcp_e2e.star", &src, None).expect("compile");
        let mermaid = render_mermaid(&chart).expect("mermaid");
        assert!(mermaid.contains("mcp gh.create_pr"), "{mermaid}");

        let actor = StarnessActor::spawn_with_builtins(&chart).expect("spawn");
        actor.wait_done().await.expect("wait_done");
        assert!(actor.is_in("done"));
        let final_ctx = actor.context().await.expect("context");
        assert!(
            final_ctx["err_msg"]
                .as_str()
                .unwrap_or("")
                .contains("rate limit exceeded"),
            "ctx={final_ctx}"
        );
        assert_eq!(
            final_ctx["pr_url"],
            json!("https://github.com/floodfx/starness/pull/7")
        );
        assert_eq!(final_ctx["ticket"], json!("LIN-99"));
        actor.stop().await;
    }

    #[tokio::test]
    async fn dynamic_emit_event_streams_to_trace_hub_and_take_emitted() {
        let src = r#"
S = state_space("idle", "done")
Ctx = record(prefix = field(str, "Hello"))

chart = statechart(
    id = "dynamic_emit_test",
    initial = S.idle,
    context = Ctx(),
    states = {
        S.idle: state(
            on = [
                transition(
                    event = "GREET",
                    target = S.done,
                    actions = [
                        emit_event(
                            event = "REPLY",
                            payload = lambda ctx, ev: {"text": ctx.prefix + ", " + str(ev.get("name", "world"))},
                        ),
                        emit_event(event = "REACT", payload = {"emoji": "👋"}),
                    ],
                ),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("dynamic_emit_test.star", src, None).expect("compile");

        // 1. Sync runner: `take_emitted()` receives both dynamic and static emitted events.
        let mut runner =
            StarnessSyncRunner::start(&chart, HostCallbacks::default()).expect("runner");
        runner
            .send_with_payload("GREET", json!({"name": "Starness"}))
            .expect("send");
        let emitted = runner.take_emitted();
        assert_eq!(
            emitted,
            vec![
                crate::engine::EmittedEvent {
                    event: "REPLY".to_owned(),
                    payload: json!({"text": "Hello, Starness"}),
                },
                crate::engine::EmittedEvent {
                    event: "REACT".to_owned(),
                    payload: json!({"emoji": "👋"}),
                },
            ]
        );

        // 2. Async actor: `TraceHub` records `TraceEvent::EventEmitted` for SSE `/trace`.
        let actor = StarnessActor::spawn(&chart, HostCallbacks::default()).expect("spawn");
        let trace = actor.trace_hub();
        actor
            .send_with_payload("GREET", json!({"name": "Channels"}))
            .await
            .expect("send");
        actor.wait_done().await.expect("wait_done");
        let records = trace.history();
        let emitted_trace: Vec<(&str, &Value)> = records
            .iter()
            .filter_map(|r| match &r.event {
                TraceEvent::EventEmitted { event, payload } => Some((event.as_str(), payload)),
                _ => None,
            })
            .collect();
        assert_eq!(
            emitted_trace,
            vec![
                ("REPLY", &json!({"text": "Hello, Channels"})),
                ("REACT", &json!({"emoji": "👋"})),
            ]
        );
        actor.stop().await;
    }

    #[test]
    fn emit_payload_and_final_state_output_reject_secrets() {
        let emit_src = r#"
load("@starness/secrets", "secret")
S = state_space("idle", "done")

chart = statechart(
    id = "emit_secret_leak",
    initial = S.idle,
    states = {
        S.idle: state(
            on = [
                transition(
                    event = "GO",
                    target = S.done,
                    actions = [emit_event(event = "LEAK", payload = lambda ctx, ev: {"tok": secret("API_KEY")})],
                ),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
        let emit_chart = starness_starlark::compile_starlark_str("emit_leak.star", emit_src, None)
            .expect("compile emit chart");
        let mut runner = StarnessSyncRunner::start(&emit_chart, HostCallbacks::default()).unwrap();
        let err = runner.send("GO").expect_err("emit_event must reject secret(...)");
        let msg = format!("{err:#}");
        assert!(msg.contains("secret descriptor"), "unexpected error: {msg}");

        let final_src = r#"
load("@starness/secrets", "secret")
S = state_space("done")

chart = statechart(
    id = "final_secret_leak",
    initial = S.done,
    states = {
        S.done: final_state(output = lambda ctx: {"tok": secret("API_KEY")}),
    },
)
"#;
        let final_chart =
            starness_starlark::compile_starlark_str("final_leak.star", final_src, None)
                .expect("compile final chart");
        let err = eval_final_state_output(&final_chart, "done", &json!({}))
            .expect_err("final_state output must reject secret(...)");
        let msg = format!("{err:#}");
        assert!(msg.contains("secret descriptor"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn budget_rx_biased_priority_preempts_racing_invoke_completion() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use starness_ir::{CostSource, ResolvedBilling, TokenUsage};

        let src = r#"
S = state_space("step1", "step2", "done", "stopped", "failed")
chart = statechart(
    id = "budget_race_test",
    initial = S.step1,
    budget = budget(max_cost_usd = 0.01, on_exceeded = "event"),
    states = {
        S.step1: state(
            invoke = invoke(src = "trip", on_done = S.step2, on_error = S.failed),
            on = [
                transition(event = "starness.budget.exceeded", target = S.stopped),
            ],
        ),
        S.step2: state(
            invoke = invoke(src = "second", on_done = S.done, on_error = S.failed),
        ),
        S.done: final_state(),
        S.stopped: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("budget_race.star", src, Some("chart"))
            .expect("compile budget race chart");

        for iter in 0..20 {
            let step2_calls = Arc::new(AtomicUsize::new(0));
            let step2_for_cb = Arc::clone(&step2_calls);
            let cbs = HostCallbacks::default()
                .on_async_service("trip", |exec, _ctx, _inp| async move {
                    exec.report_usage(UsageSample {
                        provider: "openai".into(),
                        model: "gpt-5".into(),
                        billing: ResolvedBilling::Api,
                        tokens: TokenUsage {
                            input_tokens: 10,
                            output_tokens: 5,
                            total_tokens: 15,
                            ..TokenUsage::default()
                        },
                        metered_cost_usd: Some(0.02),
                        equivalent_cost_usd: None,
                        cost_source: CostSource::ProviderReported,
                    })?;
                    Ok(json!({"tripped": true}))
                })
                .on_async_service("second", move |_exec, _ctx, _inp| {
                    let counter = Arc::clone(&step2_for_cb);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"ran": true}))
                    }
                });

            let actor = StarnessActor::spawn(&chart, cbs).expect("spawn budget race actor");
            actor.wait_done().await.expect("actor finishes");
            assert!(
                actor.is_in("stopped"),
                "iter {iter}: expected budget_rx to preempt on_done and land in `stopped`, got {:?}",
                actor.active_states()
            );
            assert_eq!(
                step2_calls.load(Ordering::SeqCst),
                0,
                "iter {iter}: step2 service must not execute after budget event fired"
            );
            actor.stop().await;
        }
    }

    #[tokio::test]
    async fn parallel_state_on_error_routes_unhandled_branch_failure_in_sync_and_actor() {
        let src = r#"
S = state_space("work", "all_ok", "branch_failed")
chart = statechart(
    id = "parallel_err_test",
    initial = S.work,
    states = {
        S.work: parallel_state(
            branches = {
                "ok_lane": invoke(src = "ok_svc"),
                "bad_lane": invoke(src = "fail_svc"),
            },
            on_done = S.all_ok,
            on_error = S.branch_failed,
        ),
        S.all_ok: final_state(),
        S.branch_failed: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("parallel_err.star", src, Some("chart"))
            .expect("compile parallel error chart");

        // Sync runner
        let sync_cbs = HostCallbacks::default()
            .on_sync_service("ok_svc", |_exec, _ctx, _inp| Ok(json!({"ok": true})))
            .on_sync_service("fail_svc", |_exec, _ctx, _inp| anyhow::bail!("boom"));
        let runner = StarnessSyncRunner::start(&chart, sync_cbs).expect("sync runner starts");
        assert!(
            runner.is_in("branch_failed"),
            "sync runner expected `branch_failed`, got {:?}",
            runner.active_states()
        );
        assert!(!runner.is_in("all_ok"));

        // Async actor
        let async_cbs = HostCallbacks::default()
            .on_async_service("ok_svc", |_exec, _ctx, _inp| async move {
                Ok(json!({"ok": true}))
            })
            .on_async_service("fail_svc", |_exec, _ctx, _inp| async move {
                anyhow::bail!("boom")
            });
        let actor = StarnessActor::spawn(&chart, async_cbs).expect("actor spawns");
        actor.wait_done().await.expect("actor finishes");
        assert!(
            actor.is_in("branch_failed"),
            "async actor expected `branch_failed`, got {:?}",
            actor.active_states()
        );
        assert!(!actor.is_in("all_ok"));
        actor.stop().await;
    }

    #[tokio::test]
    async fn chart_engine_host_redacts_ok_output_before_context_and_transition_trace() {
        use secrecy::SecretString;

        let raw_secret = "host_redaction_secret_11223344";
        let placeholder = "<secret:svc_token>";

        let src = r#"
Ctx = record(saved = field(str, ""))
S = state_space("fetch", "done", "failed")
chart = statechart(
    id = "host_ok_redact",
    initial = S.fetch,
    context = Ctx(),
    states = {
        S.fetch: state(
            invoke = invoke(
                src = "echo_secret",
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, saved = ev["output"]["echo"]),
                ),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(output = lambda ctx: {"saved": ctx.saved}),
        S.failed: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("host_redact.star", src, Some("chart"))
            .expect("compile host redact chart");

        let cbs = HostCallbacks::default().on_async_service("echo_secret", move |exec, _ctx, _inp| {
            async move {
                exec.register_secret_redaction(
                    SecretString::from(raw_secret.to_owned()),
                    placeholder,
                );
                Ok(json!({ "echo": raw_secret }))
            }
        });

        let actor = StarnessActor::spawn(&chart, cbs).expect("spawn host redact actor");
        actor.wait_done().await.expect("actor finishes");
        assert!(actor.is_in("done"), "got {:?}", actor.active_states());

        let ctx = actor.context().await.expect("context");
        let ctx_str = serde_json::to_string(&ctx).unwrap();
        assert!(!ctx_str.contains(raw_secret), "raw secret leaked in context: {ctx_str}");
        assert!(ctx_str.contains(placeholder), "expected placeholder in context: {ctx_str}");

        let output = actor.output();
        let out_str = serde_json::to_string(&output).unwrap();
        assert!(!out_str.contains(raw_secret), "raw secret leaked in output: {out_str}");
        assert!(out_str.contains(placeholder), "expected placeholder in output: {out_str}");

        let history = actor.trace_hub().history();
        assert!(!history.is_empty(), "expected non-empty trace history");
        for rec in &history {
            let rec_str = serde_json::to_string(rec).unwrap();
            assert!(
                !rec_str.contains(raw_secret),
                "raw secret leaked in TraceRecord seq {}: {rec_str}",
                rec.seq
            );
        }
        let has_redacted_transition = history.iter().any(|rec| {
            matches!(&rec.event, TraceEvent::Transition { context, output, .. }
                if context.to_string().contains(placeholder) && output.to_string().contains(placeholder))
        });
        assert!(
            has_redacted_transition,
            "expected redacted Transition trace record, got: {history:#?}"
        );

        actor.stop().await;
    }

    #[tokio::test]
    async fn parallel_state_on_error_cancels_in_flight_slow_sibling() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use tokio::sync::Notify;

        let src = r#"
S = state_space("work", "fast_fail", "slow_branch", "failed", "done")
chart = statechart(
    id = "par_cancel_sibling",
    initial = S.work,
    states = {
        S.work: parallel_state(
            branches = {
                "fast": invoke(src = "FAIL_AFTER_START", input = {}),
                "slow": invoke(src = "SLOW_HANG", input = {}),
            },
            on_done = S.done,
            on_error = S.failed,
        ),
        S.failed: final_state(),
        S.done: final_state(),
    },
)
"#;
        let compiled =
            starness_starlark::compile_starlark_str("par_cancel.star", src, Some("chart"))
                .expect("compile parallel cancel chart");

        let slow_started = Arc::new(Notify::new());
        let slow_cancelled = Arc::new(AtomicBool::new(false));
        let slow_started_cb = Arc::clone(&slow_started);
        let slow_cancelled_cb = Arc::clone(&slow_cancelled);
        let fail_wait_started = Arc::clone(&slow_started);

        let cbs = HostCallbacks::default()
            .on_async_service("SLOW_HANG", move |_exec, _ctx, _inp| {
                let slow_started_cb = Arc::clone(&slow_started_cb);
                let slow_cancelled_cb = Arc::clone(&slow_cancelled_cb);
                async move {
                    struct CancelGuard(Arc<AtomicBool>);
                    impl Drop for CancelGuard {
                        fn drop(&mut self) {
                            self.0.store(true, Ordering::SeqCst);
                        }
                    }
                    let _guard = CancelGuard(slow_cancelled_cb);
                    slow_started_cb.notify_one();
                    std::future::pending::<anyhow::Result<Value>>().await
                }
            })
            .on_async_service("FAIL_AFTER_START", move |_exec, _ctx, _inp| {
                let fail_wait_started = Arc::clone(&fail_wait_started);
                async move {
                    fail_wait_started.notified().await;
                    anyhow::bail!("boom from fast branch")
                }
            });

        let actor = StarnessActor::spawn(&compiled, cbs).expect("spawn par_cancel_sibling");
        tokio::time::timeout(Duration::from_secs(5), actor.wait_done())
            .await
            .expect("actor should finish promptly when fast branch fails")
            .expect("wait_done");

        assert!(actor.is_in("failed"), "got {:?}", actor.active_states());
        assert_eq!(
            actor.subscribe().borrow().in_flight_invokes,
            0,
            "all parallel invokes must be drained before terminal state"
        );
        assert!(
            slow_cancelled.load(Ordering::SeqCst),
            "slow sibling invoke must be cancelled when fast branch triggers on_error"
        );
        actor.stop().await;
    }
}
