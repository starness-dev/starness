//! Explicit per-invocation capability handle passed to drivers and host service callbacks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use starness_ir::UsageTotals;
use starness_starlark::{CompiledAgentTool, CompiledChart, TypeRegistry};
use starlark::values::OwnedFrozenValue;
use tokio_util::sync::CancellationToken;

use crate::HostCallbacks;
use crate::engine::{ActorMailbox, ChildMailboxMap, EngineClock, RealClock};
use crate::trace::{ProgressKind, TraceEvent, TraceHub};
use crate::usage::{BudgetViolation, UsageSample, UsageTracker};

/// Identity of one `invoke`, attached to every trace record emitted during its execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvokeMeta {
    pub invoke_id: String,
    pub state: String,
    pub src: String,
    pub ordinal: usize,
    pub branch_name: Option<String>,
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

/// Per-instance object blob store scope attached to [`ExecCtx`] for resolving `blob_id` attachments.
#[derive(Clone)]
pub struct BlobRuntimeScope {
    pub store: Arc<crate::blob_store::ObjectBlobStore>,
    pub machine_id: String,
    pub instance_id: String,
}

/// Explicit per-invocation capability handle carrying tracing, budget accounting,
/// secret redaction, clock, MCP tool evaluation, blob resolution, and child statechart runtime access.
#[derive(Clone)]
pub struct ExecCtx {
    trace_hub: Option<Arc<TraceHub>>,
    invoke_meta: Option<InvokeMeta>,
    redactions: Arc<Mutex<Vec<(SecretString, String)>>>,
    tools: Option<ToolRuntimeScope>,
    statecharts: Option<StateChartRuntimeScope>,
    blob_scope: Option<BlobRuntimeScope>,
    clock: Arc<dyn EngineClock>,
    cancel_token: CancellationToken,
}

impl Default for ExecCtx {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl std::fmt::Debug for ExecCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecCtx")
            .field("machine_id", &self.machine_id())
            .field("instance_id", &self.instance_id())
            .field("invoke_meta", &self.invoke_meta)
            .field("has_tools", &self.tools.is_some())
            .field("has_statecharts", &self.statecharts.is_some())
            .field("has_blob_scope", &self.blob_scope.is_some())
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
            blob_scope: None,
            clock: Arc::new(RealClock::new()),
            cancel_token: CancellationToken::new(),
        }
    }

    /// Attaches the [`EngineClock`] used by `@starness/clock` and child statecharts.
    #[must_use]
    pub fn with_blob_scope(mut self, blob_scope: Option<BlobRuntimeScope>) -> Self {
        self.blob_scope = blob_scope;
        self
    }

    pub fn blob_scope(&self) -> Option<&BlobRuntimeScope> {
        self.blob_scope.as_ref()
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn EngineClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Returns the execution clock bound to this invocation (defaults to [`RealClock`]).
    pub fn clock(&self) -> &Arc<dyn EngineClock> {
        &self.clock
    }

    #[must_use]
    pub fn with_cancel_token(mut self, cancel_token: CancellationToken) -> Self {
        self.cancel_token = cancel_token;
        self
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel_token
    }

    pub async fn cancelled(&self) {
        self.cancel_token.cancelled().await;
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

    pub fn instance_id(&self) -> Option<&str> {
        self.trace_hub().and_then(|h| h.instance_id())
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

    /// Records normalized token and cost usage on this invocation's [`TraceHub`] and ancestors
    /// via a single `UsageTracker` rollup path, raising budget warning/exceeded events or failing
    /// if a hard cap is crossed.
    pub fn report_usage(&self, sample: UsageSample) -> anyhow::Result<()> {
        let (Some(hub), Some(meta)) = (&self.trace_hub, &self.invoke_meta) else {
            return Ok(());
        };
        let (totals, unpriced_warn, log_messages, hard_fail): (
            UsageTotals,
            Option<String>,
            Vec<String>,
            Option<String>,
        ) = hub.usage_tracker().record_and_dispatch(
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
            totals,
        });
        if let Some(warn_msg) = unpriced_warn {
            self.report_progress(ProgressKind::Log, warn_msg);
        }
        for msg in log_messages {
            self.report_progress(ProgressKind::Log, msg);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_id_delegates_to_trace_hub() {
        assert_eq!(ExecCtx::empty().instance_id(), None);

        let uninstanced = TraceHub::new("m_plain", HashMap::new());
        assert_eq!(ExecCtx::new(Some(uninstanced), None).instance_id(), None);

        let instanced = TraceHub::with_instance_context(
            "m_hosted",
            Some("inst-abc-1".to_owned()),
            0,
            HashMap::new(),
            16,
        );
        let ctx = ExecCtx::new(Some(instanced), None);
        assert_eq!(ctx.machine_id(), Some("m_hosted"));
        assert_eq!(ctx.instance_id(), Some("inst-abc-1"));
    }
}
