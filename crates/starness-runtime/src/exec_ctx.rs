//! Explicit per-invocation capability handle passed to drivers and host service callbacks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use starness_ir::{BUDGET_EXCEEDED_EVENT, BUDGET_WARNING_EVENT, UsageTotals};
use starness_starlark::{CompiledAgentTool, CompiledChart, TypeRegistry};
use starlark::values::OwnedFrozenValue;

use crate::HostCallbacks;
use crate::engine::{ActorMailbox, ChildMailboxMap};
use crate::trace::{ProgressKind, TraceEvent, TraceHub};
use crate::usage::{BudgetCheckOutcome, BudgetViolation, UsageSample, UsageTracker};

/// Identity of one `invoke`, attached to every trace record emitted during its execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvokeMeta {
    pub invoke_id: String,
    pub state: String,
    pub src: String,
    pub ordinal: usize,
}

/// Per-invocation Starlark MCP tool evaluation context attached to [`ExecCtx`].
#[derive(Clone)]
pub struct ToolRuntimeScope {
    pub tools: Arc<Vec<CompiledAgentTool>>,
    pub type_registry: Arc<TypeRegistry>,
    pub context_record_type: Option<OwnedFrozenValue>,
    pub ctx_snapshot: Value,
}

/// Per-invocation child statechart registry attached to [`ExecCtx`].
#[derive(Clone)]
pub struct StateChartRuntimeScope {
    pub child_charts: Arc<Vec<Option<Arc<CompiledChart>>>>,
    pub child_charts_by_id: Arc<HashMap<String, Arc<CompiledChart>>>,
    pub callbacks: Arc<HostCallbacks>,
    pub nesting_depth: u32,
    pub parent_mailbox: Option<ActorMailbox>,
    pub parent_children: ChildMailboxMap,
    pub invoke_id: String,
    pub auto_forward: bool,
}

/// Explicit per-invocation capability handle carrying tracing, budget accounting,
/// secret redaction, MCP tool evaluation, and child statechart runtime access.
#[derive(Clone, Default)]
pub struct ExecCtx {
    trace_hub: Option<Arc<TraceHub>>,
    invoke_meta: Option<InvokeMeta>,
    redactions: Arc<Mutex<Vec<(SecretString, String)>>>,
    tools: Option<ToolRuntimeScope>,
    statecharts: Option<StateChartRuntimeScope>,
}

impl std::fmt::Debug for ExecCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecCtx")
            .field("machine_id", &self.machine_id())
            .field("invoke_meta", &self.invoke_meta)
            .field("has_tools", &self.tools.is_some())
            .field("has_statecharts", &self.statecharts.is_some())
            .finish_non_exhaustive()
    }
}

impl ExecCtx {
    /// Returns an empty handle with no tracing, budget, tools, or child charts.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Creates a handle for one service invocation.
    #[must_use]
    pub fn new(trace_hub: Option<Arc<TraceHub>>, invoke_meta: Option<InvokeMeta>) -> Self {
        Self {
            trace_hub,
            invoke_meta,
            redactions: Arc::new(Mutex::new(Vec::new())),
            tools: None,
            statecharts: None,
        }
    }

    #[must_use]
    pub fn with_tools(mut self, tools: Option<ToolRuntimeScope>) -> Self {
        self.tools = tools;
        self
    }

    #[must_use]
    pub fn with_statecharts(mut self, statecharts: Option<StateChartRuntimeScope>) -> Self {
        self.statecharts = statecharts;
        self
    }

    pub fn trace_hub(&self) -> Option<&Arc<TraceHub>> {
        self.trace_hub.as_ref()
    }

    pub fn invoke_meta(&self) -> Option<&InvokeMeta> {
        self.invoke_meta.as_ref()
    }

    pub fn tool_runtime(&self) -> Option<&ToolRuntimeScope> {
        self.tools.as_ref()
    }

    pub fn statechart_runtime(&self) -> Option<&StateChartRuntimeScope> {
        self.statecharts.as_ref()
    }

    pub fn machine_id(&self) -> Option<&str> {
        self.trace_hub.as_deref().map(TraceHub::machine_id)
    }

    pub fn usage_tracker(&self) -> Option<&Arc<UsageTracker>> {
        self.trace_hub.as_deref().map(TraceHub::usage_tracker)
    }

    /// Returns `true` when progress events have an active trace destination.
    pub fn progress_enabled(&self) -> bool {
        self.trace_hub.is_some() && self.invoke_meta.is_some()
    }

    /// Emits a scrubbed [`TraceEvent::ServiceProgress`] chunk if tracing is active.
    pub fn report_progress(&self, stream: ProgressKind, chunk: impl Into<String>) {
        if let (Some(hub), Some(meta)) = (&self.trace_hub, &self.invoke_meta) {
            hub.emit(TraceEvent::ServiceProgress {
                invoke_id: meta.invoke_id.clone(),
                state: meta.state.clone(),
                src: meta.src.clone(),
                stream,
                chunk: self.scrub_text(&chunk.into()),
            });
        }
    }

    /// Registers a secret redaction pair (`needle` -> `placeholder`) on this invocation.
    pub fn register_secret_redaction(&self, needle: SecretString, placeholder: &str) {
        if needle.expose_secret().is_empty() {
            return;
        }
        let mut guard = self
            .redactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .iter()
            .any(|(n, _)| n.expose_secret() == needle.expose_secret())
        {
            return;
        }
        guard.push((needle, placeholder.to_owned()));
        guard.sort_by_key(|a| std::cmp::Reverse(a.0.expose_secret().len()));
    }

    pub fn scrub_text(&self, text: &str) -> String {
        let guard = self
            .redactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::builtins::secrets::scrub_with_entries(text, &guard)
    }

    pub fn scrub_json(&self, val: &Value) -> Value {
        let guard = self
            .redactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::builtins::secrets::scrub_json_with_entries(val, &guard)
    }

    /// Scrubs registered secret values from both `Ok(Value)` and `Err` outcomes.
    pub fn scrub_outcome(&self, res: anyhow::Result<Value>) -> anyhow::Result<Value> {
        let guard = self
            .redactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::builtins::secrets::scrub_outcome_with_entries(res, &guard)
    }

    /// Pre-call budget gate checked before LLM, decision, and ACP calls.
    pub fn check_budget_before_invoke(&self) -> anyhow::Result<()> {
        if let Some(hub) = &self.trace_hub {
            hub.usage_tracker().check_before_invoke()?;
        }
        Ok(())
    }

    /// Checks whether an incremental streaming usage update crosses a hard budget cap.
    pub fn check_streaming_budget(
        &self,
        incremental_tokens: u64,
        incremental_metered_usd: f64,
    ) -> Option<BudgetViolation> {
        self.trace_hub.as_ref().and_then(|hub| {
            hub.usage_tracker()
                .check_streaming_cap(incremental_tokens, incremental_metered_usd)
        })
    }

    /// Records normalized token and cost usage on this invocation's [`TraceHub`] and ancestors,
    /// raising budget warning/exceeded events or failing if a hard cap is crossed.
    pub fn report_usage(&self, sample: UsageSample) -> anyhow::Result<()> {
        let (Some(hub), Some(meta)) = (&self.trace_hub, &self.invoke_meta) else {
            return Ok(());
        };
        let (totals, outcome, unpriced_warn) = hub.usage_tracker().record_local(
            &meta.invoke_id,
            &meta.state,
            &meta.src,
            sample.clone(),
        );
        hub.emit(TraceEvent::UsageRecorded {
            invoke_id: meta.invoke_id.clone(),
            state: meta.state.clone(),
            src: meta.src.clone(),
            provider: sample.provider.clone(),
            model: sample.model.clone(),
            billing: sample.billing,
            tokens: sample.tokens,
            metered_cost_usd: sample.metered_cost_usd,
            equivalent_cost_usd: sample.equivalent_cost_usd,
            cost_source: sample.cost_source,
            totals: totals.clone(),
        });
        if let Some(warn_msg) = unpriced_warn {
            self.report_progress(ProgressKind::Log, warn_msg);
        }

        let mut hard_fail: Option<String> = None;
        let mut handle_outcome =
            |target_hub: &TraceHub, target_totals: &UsageTotals, target_outcome: BudgetCheckOutcome| {
                match target_outcome {
                    BudgetCheckOutcome::Ok => {}
                    BudgetCheckOutcome::Warning(v) => {
                        self.report_progress(ProgressKind::Log, v.message.clone());
                        target_hub.raise_budget_event(
                            BUDGET_WARNING_EVENT,
                            serde_json::json!({
                                "metric": v.metric,
                                "limit": v.limit,
                                "actual": v.actual,
                                "message": v.message,
                                "totals": target_totals,
                            }),
                        );
                    }
                    BudgetCheckOutcome::ExceededEvent(v) => {
                        self.report_progress(ProgressKind::Log, v.message.clone());
                        target_hub.raise_budget_event(
                            BUDGET_EXCEEDED_EVENT,
                            serde_json::json!({
                                "metric": v.metric,
                                "limit": v.limit,
                                "actual": v.actual,
                                "message": v.message,
                                "totals": target_totals,
                            }),
                        );
                    }
                    BudgetCheckOutcome::ExceededFail(v) => {
                        if hard_fail.is_none() {
                            hard_fail = Some(v.message);
                        }
                    }
                }
            };

        handle_outcome(hub, &totals, outcome);

        let mut ancestor = hub.parent_hub().map(Arc::clone);
        while let Some(parent_hub) = ancestor {
            let (p_totals, p_outcome, _) = parent_hub.usage_tracker().record_local(
                &meta.invoke_id,
                &meta.state,
                &meta.src,
                sample.clone(),
            );
            handle_outcome(&parent_hub, &p_totals, p_outcome);
            ancestor = parent_hub.parent_hub().map(Arc::clone);
        }

        if let Some(msg) = hard_fail {
            Err(anyhow::anyhow!("{msg}"))
        } else {
            Ok(())
        }
    }

    pub(crate) fn started(&self, input: &Value) {
        if let (Some(hub), Some(meta)) = (&self.trace_hub, &self.invoke_meta) {
            hub.emit(TraceEvent::ServiceStarted {
                invoke_id: meta.invoke_id.clone(),
                state: meta.state.clone(),
                src: meta.src.clone(),
                input: self.scrub_json(input),
            });
        }
    }

    pub(crate) fn finished(&self, result: Result<&Value, String>, started: Instant) {
        if let (Some(hub), Some(meta)) = (&self.trace_hub, &self.invoke_meta) {
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (ok, output, error) = match result {
                Ok(v) => (true, Some(self.scrub_json(v)), None),
                Err(e) => (false, None, Some(self.scrub_text(&e))),
            };
            hub.emit(TraceEvent::ServiceFinished {
                invoke_id: meta.invoke_id.clone(),
                state: meta.state.clone(),
                src: meta.src.clone(),
                ok,
                output,
                error,
                duration_ms,
            });
        }
    }
}
