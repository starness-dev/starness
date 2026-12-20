//! Lossless, ordered execution traces for running statecharts.
//!
//! Every [`StarnessSyncRunner`](crate::StarnessSyncRunner) and
//! [`StarnessActor`](crate::StarnessActor) owns a [`TraceHub`]. The hub records:
//!
//! * engine lifecycle (`started`, every `transition`, `event_dropped`, `error`, `stopped`), and
//! * invoked-service lifecycle (`service_started`, streaming `service_progress`, `service_finished`).
//!
//! Subscribers attach with [`TraceHub::subscribe`] from any task or thread. Each subscriber gets
//! its own unbounded queue, so a slow consumer never loses records and never slows the machine
//! down (it only buffers). Records retained in the hub's history (default: the last
//! [`DEFAULT_HISTORY_CAPACITY`] records) are replayed first, so a subscriber that attaches after
//! the machine started still sees `started` and everything since, with no gaps or duplicates.
//!
//! Services report streaming output with [`ExecCtx::report_progress`](crate::ExecCtx::report_progress).
//! The built-in `@starness/acp`, `@starness/exec`, and `@starness/http` drivers already do; custom
//! [`HostCallbacks`](crate::HostCallbacks) services can call it too. It is a cheap no-op when the
//! current service is not being traced.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use starness_ir::{BudgetDef, BudgetOverride, CostSource, ResolvedBilling, TokenUsage, UsageTotals};
use tokio::sync::mpsc;

use crate::usage::{UsageReport, UsageSnapshot, UsageTracker};

/// Callback invoked by [`TraceHub`] to raise built-in budget events into the running statechart.
pub type BudgetEventSink = Arc<dyn Fn(String, Value) + Send + Sync>;

/// Number of records a [`TraceHub`] keeps for replay to late subscribers.
pub const DEFAULT_HISTORY_CAPACITY: usize = 10_000;

/// Category of a streaming [`TraceEvent::ServiceProgress`] chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressKind {
    /// Assistant message text streamed by an agent.
    AgentText,
    /// Reasoning / "thinking" text streamed by an agent.
    AgentThought,
    /// An agent tool call starting or changing status.
    ToolCall,
    /// An agent's execution plan update.
    Plan,
    /// A structured artifact submitted by an agent via a turn-scoped MCP `artifact_tool`.
    Artifact,
    /// One line of subprocess standard output.
    Stdout,
    /// One line of subprocess standard error.
    Stderr,
    /// HTTP request / response summary.
    Http,
    /// Free-form log line from a custom service.
    Log,
}

/// Snapshot of an event as seen by the trace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TraceEventInfo {
    /// Event type, e.g. `"APPROVED"` or `"starness.done.actor.planner"`.
    #[serde(rename = "type")]
    pub event_type: String,
    /// Event payload (`null` when absent).
    pub payload: Value,
    /// Provenance: `external`, `internal`, `done_actor`, `error_actor`, `after`, `init`, ...
    pub origin: Value,
}

/// One kind of trace record. Serialized with a `kind` tag (`"transition"`, `"service_progress"`, ...).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // records are short-lived and cloned per subscriber anyway
pub enum TraceEvent {
    /// The machine entered its initial configuration.
    Started {
        states: Vec<String>,
        actions: Vec<String>,
        context: Value,
        status: String,
    },
    /// One event was processed to completion (a macrostep).
    Transition {
        event: TraceEventInfo,
        /// Active leaf states before the step.
        from: Vec<String>,
        /// Active leaf states after the step.
        to: Vec<String>,
        /// Actions and reducers executed, in order (reducers shown as `assign <fn>`).
        actions: Vec<String>,
        /// Whether configuration or context changed.
        changed: bool,
        /// `true` when no transition matched the event.
        unhandled: bool,
        /// Context after the step.
        context: Value,
        status: String,
        /// Machine output (non-null once done with an output).
        output: Value,
        /// Machine error message (once errored).
        error: Option<String>,
    },
    /// An event was dropped without being processed.
    EventDropped { event_type: String, reason: String },
    /// A step failed.
    Error { message: String },
    /// The machine was stopped.
    Stopped { states: Vec<String>, status: String },
    /// An invoked service started.
    ServiceStarted {
        invoke_id: String,
        state: String,
        src: String,
        input: Value,
    },
    /// A chunk of streaming output from a running service.
    ServiceProgress {
        invoke_id: String,
        state: String,
        src: String,
        stream: ProgressKind,
        chunk: String,
    },
    /// An invoked service completed or failed.
    ServiceFinished {
        invoke_id: String,
        state: String,
        src: String,
        ok: bool,
        output: Option<Value>,
        error: Option<String>,
        duration_ms: u64,
    },
    /// Normalized token and cost usage recorded for one LLM, decision, or ACP call.
    UsageRecorded {
        invoke_id: String,
        state: String,
        src: String,
        provider: String,
        model: String,
        billing: ResolvedBilling,
        tokens: TokenUsage,
        #[serde(skip_serializing_if = "Option::is_none")]
        metered_cost_usd: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        equivalent_cost_usd: Option<f64>,
        cost_source: CostSource,
        totals: UsageTotals,
    },
    /// An external event emitted by an `emit_event(...)` action.
    EventEmitted {
        event: String,
        payload: Value,
    },
}

/// A sequenced, timestamped [`TraceEvent`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TraceRecord {
    /// Monotonic sequence number within one machine run, starting at `1`.
    pub seq: u64,
    /// Milliseconds since the hub was created.
    pub t_ms: u64,
    /// Machine id.
    pub machine: String,
    /// Optional instance id when running inside a multi-instance host (`starness serve`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Parent statechart's invoke ID when this record was emitted by a nested child statechart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_invoke_id: Option<String>,
    /// Full statechart nesting path (e.g. `["main", "verify_flow"]`) for nested child statecharts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_path: Option<Vec<String>>,
    #[serde(flatten)]
    pub event: TraceEvent,
}

impl TraceRecord {
    /// Serializes the record as one JSON line (no trailing newline).
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|e| {
            format!(r#"{{"seq":{},"kind":"serialize_error","error":"{e}"}}"#, self.seq)
        })
    }
}

struct HubInner {
    seq: u64,
    history: VecDeque<TraceRecord>,
    history_cap: usize,
    subscribers: Vec<mpsc::UnboundedSender<TraceRecord>>,
    service_error_counts: BTreeMap<String, usize>,
    service_error_samples: BTreeMap<String, String>,
    transition_count: usize,
    tool_errors: Vec<(String, String, Option<String>)>,
    closed: bool,
}

/// Fan-out point for one machine run's [`TraceRecord`]s.
pub struct TraceHub {
    machine_id: String,
    instance_id: Option<String>,
    parent_invoke_id: Option<String>,
    machine_path: Option<Vec<String>>,
    parent_hub: Option<Arc<TraceHub>>,
    started: Instant,
    action_labels: HashMap<String, String>,
    usage_tracker: Arc<UsageTracker>,
    inner: Arc<Mutex<HubInner>>,
}

impl std::fmt::Debug for TraceHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraceHub")
            .field("machine_id", &self.machine_id)
            .field("instance_id", &self.instance_id)
            .finish_non_exhaustive()
    }
}

impl TraceHub {
    /// Creates a hub for `machine_id`. `action_labels` maps internal action names
    /// (e.g. `__starlark_assign_0`) to readable labels (e.g. `assign save_plan`).
    pub fn new(machine_id: impl Into<String>, action_labels: HashMap<String, String>) -> Arc<Self> {
        Self::with_history_capacity(machine_id, action_labels, DEFAULT_HISTORY_CAPACITY)
    }

    /// Like [`TraceHub::new`] with a custom replay history size (`0` disables replay).
    pub fn with_history_capacity(
        machine_id: impl Into<String>,
        action_labels: HashMap<String, String>,
        history_cap: usize,
    ) -> Arc<Self> {
        Self::with_instance_context(machine_id, None, 0, action_labels, history_cap)
    }

    /// Creates a hub optionally scoped to a specific `instance_id` and starting sequence offset.
    pub fn with_instance_context(
        machine_id: impl Into<String>,
        instance_id: Option<String>,
        base_seq: u64,
        action_labels: HashMap<String, String>,
        history_cap: usize,
    ) -> Arc<Self> {
        Self::with_instance_context_and_sink(
            machine_id,
            instance_id,
            base_seq,
            action_labels,
            history_cap,
            None,
        )
    }

    pub(crate) fn with_instance_context_and_sink(
        machine_id: impl Into<String>,
        instance_id: Option<String>,
        base_seq: u64,
        action_labels: HashMap<String, String>,
        history_cap: usize,
        budget_event_sink: Option<BudgetEventSink>,
    ) -> Arc<Self> {
        Self::with_options(
            machine_id,
            instance_id,
            base_seq,
            action_labels,
            history_cap,
            budget_event_sink,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_options(
        machine_id: impl Into<String>,
        instance_id: Option<String>,
        base_seq: u64,
        action_labels: HashMap<String, String>,
        history_cap: usize,
        budget_event_sink: Option<BudgetEventSink>,
        parent_usage: Option<Arc<UsageTracker>>,
        usage_snapshot: Option<UsageSnapshot>,
    ) -> Arc<Self> {
        let usage_tracker = Arc::new(UsageTracker::with_parent_and_scope(
            None,
            parent_usage,
            None,
            budget_event_sink.clone(),
        ));
        if let Some(snap) = usage_snapshot {
            usage_tracker.hydrate_from_snapshot(snap);
        }
        Arc::new(Self {
            machine_id: machine_id.into(),
            instance_id,
            parent_invoke_id: None,
            machine_path: None,
            parent_hub: None,
            started: Instant::now(),
            action_labels,
            usage_tracker,
            inner: Arc::new(Mutex::new(HubInner {
                seq: base_seq,
                history: VecDeque::new(),
                history_cap,
                subscribers: Vec::new(),
                service_error_counts: BTreeMap::new(),
                service_error_samples: BTreeMap::new(),
                transition_count: 0,
                tool_errors: Vec::new(),
                closed: false,
            })),
        })
    }

    /// Creates a child [`TraceHub`] sharing `parent`'s sequence counter, clock, history, and
    /// subscribers, while stamping emitted records with `parent_invoke_id` and `machine_path`
    /// and rolling usage up into `parent`'s [`UsageTracker`].
    pub fn child_scope(
        parent: &Arc<TraceHub>,
        child_machine_id: impl Into<String>,
        parent_invoke_id: impl Into<String>,
        action_labels: HashMap<String, String>,
    ) -> Arc<Self> {
        Self::child_scope_with_sink(parent, child_machine_id, parent_invoke_id, action_labels, None)
    }

    pub(crate) fn child_scope_with_sink(
        parent: &Arc<TraceHub>,
        child_machine_id: impl Into<String>,
        parent_invoke_id: impl Into<String>,
        action_labels: HashMap<String, String>,
        budget_event_sink: Option<BudgetEventSink>,
    ) -> Arc<Self> {
        let child_id = child_machine_id.into();
        let mut path = parent
            .machine_path
            .clone()
            .unwrap_or_else(|| vec![parent.machine_id.clone()]);
        path.push(child_id.clone());
        Arc::new(Self {
            machine_id: child_id.clone(),
            instance_id: parent.instance_id.clone(),
            parent_invoke_id: Some(parent_invoke_id.into()),
            machine_path: Some(path),
            parent_hub: Some(Arc::clone(parent)),
            started: parent.started,
            action_labels,
            usage_tracker: Arc::new(UsageTracker::with_parent_and_scope(
                None,
                Some(Arc::clone(&parent.usage_tracker)),
                Some(child_id),
                budget_event_sink,
            )),
            inner: Arc::clone(&parent.inner),
        })
    }

    /// Returns the nesting path for this hub (or `[machine_id]` if root).
    pub fn machine_path(&self) -> Vec<String> {
        self.machine_path
            .clone()
            .unwrap_or_else(|| vec![self.machine_id.clone()])
    }

    /// Records an external event emitted by an `emit_event(...)` action.
    pub fn record_emitted(&self, event: String, payload: Value) {
        self.emit(TraceEvent::EventEmitted { event, payload });
    }

    /// Returns the run-level [`UsageTracker`] owned by this hub.
    pub fn usage_tracker(&self) -> &Arc<UsageTracker> {
        &self.usage_tracker
    }

    /// Returns a snapshot of the cumulative usage report for this run.
    pub fn usage_report(&self) -> UsageReport {
        self.usage_tracker.report()
    }

    /// Returns a persistable snapshot of this run's usage tracker state.
    pub fn usage_snapshot(&self) -> UsageSnapshot {
        self.usage_tracker.snapshot()
    }

    /// Sets (or merges strictly) a chart-level [`BudgetDef`] onto this run's [`UsageTracker`].
    pub fn apply_budget(&self, budget: &BudgetDef) {
        self.usage_tracker.apply_budget(budget);
    }

    /// Applies a partial host/CLI [`BudgetOverride`] onto this run's [`UsageTracker`].
    pub fn apply_budget_override(&self, ov: &BudgetOverride) {
        self.usage_tracker.apply_budget_override(ov);
    }

    /// Returns unbounded counts of failed service invocations (`ServiceFinished { ok: false }`)
    /// keyed by service `src`, unaffected by `history_cap` eviction.
    pub fn service_error_counts(&self) -> BTreeMap<String, usize> {
        self.lock().service_error_counts.clone()
    }

    /// Returns the first non-empty error message observed per failed service `src`.
    pub fn service_error_samples(&self) -> BTreeMap<String, String> {
        self.lock().service_error_samples.clone()
    }

    /// Returns unbounded count of `Transition` trace events emitted during this run.
    pub fn transition_count(&self) -> usize {
        self.lock().transition_count
    }

    /// Returns unbounded structured tool error tuples `(tool, message, call_id)`.
    pub fn tool_errors(&self) -> Vec<(String, String, Option<String>)> {
        self.lock().tool_errors.clone()
    }

    /// Machine id this hub traces.
    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    /// Optional instance id this hub traces.
    pub fn instance_id(&self) -> Option<&str> {
        self.instance_id.as_deref()
    }

    fn lock(&self) -> MutexGuard<'_, HubInner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records `event`, assigning the next sequence number, and delivers it to every subscriber.
    pub fn emit(&self, event: TraceEvent) {
        let mut inner = self.lock();
        if inner.closed {
            return;
        }
        if matches!(&event, TraceEvent::Transition { .. }) {
            inner.transition_count += 1;
        }
        if let TraceEvent::ServiceFinished {
            invoke_id,
            src,
            ok,
            output,
            error,
            ..
        } = &event
        {
            let call_id = (!invoke_id.is_empty()).then(|| invoke_id.clone());
            if !ok {
                *inner.service_error_counts.entry(src.clone()).or_insert(0) += 1;
                let err_msg = error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("service invocation failed");
                inner
                    .service_error_samples
                    .entry(src.clone())
                    .or_insert_with(|| err_msg.to_owned());
                inner
                    .tool_errors
                    .push((src.clone(), err_msg.to_owned(), call_id));
            } else if let Some(out) = output
                && out.get("is_error").and_then(Value::as_bool) == Some(true)
            {
                let msg = out
                    .get("text")
                    .or_else(|| out.get("error"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool returned is_error=true");
                inner
                    .tool_errors
                    .push((src.clone(), msg.to_owned(), call_id));
            }
        }
        inner.seq += 1;
        let record = TraceRecord {
            seq: inner.seq,
            t_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            machine: self.machine_id.clone(),
            instance_id: self.instance_id.clone(),
            parent_invoke_id: self.parent_invoke_id.clone(),
            machine_path: self.machine_path.clone(),
            event,
        };
        inner
            .subscribers
            .retain(|tx| tx.send(record.clone()).is_ok());
        if inner.history_cap > 0 {
            if inner.history.len() == inner.history_cap {
                inner.history.pop_front();
            }
            inner.history.push_back(record);
        }
    }

    /// Subscribes to this run's trace. Retained history is replayed first, then live records
    /// follow in order with no gaps or duplicates. After [`TraceHub::close`] the receiver
    /// yields the replayed history and then ends.
    pub fn subscribe(&self) -> TraceReceiver {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.lock();
        for record in &inner.history {
            let _ = tx.send(record.clone());
        }
        if !inner.closed {
            inner.subscribers.push(tx);
        }
        TraceReceiver { rx }
    }

    /// Returns a copy of the retained history.
    pub fn history(&self) -> Vec<TraceRecord> {
        self.lock().history.iter().cloned().collect()
    }

    /// Stops accepting records and ends every subscriber's stream once drained.
    /// Child-scoped hubs leave the shared parent stream open.
    pub fn close(&self) {
        if self.parent_hub.is_some() {
            return;
        }
        let mut inner = self.lock();
        inner.closed = true;
        inner.subscribers.clear();
    }

    pub(crate) fn label_actions<'a>(&self, names: impl Iterator<Item = &'a str>) -> Vec<String> {
        names
            .map(|n| {
                self.action_labels
                    .get(n)
                    .cloned()
                    .unwrap_or_else(|| n.to_owned())
            })
            .collect()
    }

    pub(crate) fn strip_machine_prefix(&self, ids: Vec<String>) -> Vec<String> {
        ids.into_iter()
            .map(|s| {
                starness_ir::StatePath::parse(&s)
                    .strip_machine_prefix(&self.machine_id)
                    .as_dotted()
            })
            .collect()
    }
}

/// Receiving end of a trace subscription. Usable from async code ([`TraceReceiver::recv`])
/// or plain threads ([`TraceReceiver::blocking_recv`]).
#[derive(Debug)]
pub struct TraceReceiver {
    rx: mpsc::UnboundedReceiver<TraceRecord>,
}

impl TraceReceiver {
    /// Waits for the next record; `None` once the hub is closed and the queue is drained.
    pub async fn recv(&mut self) -> Option<TraceRecord> {
        self.rx.recv().await
    }

    /// Blocking variant of [`TraceReceiver::recv`] for non-async threads.
    /// Panics if called from inside an async runtime context.
    pub fn blocking_recv(&mut self) -> Option<TraceRecord> {
        self.rx.blocking_recv()
    }

    /// Returns the next record if one is queued.
    pub fn try_recv(&mut self) -> Option<TraceRecord> {
        self.rx.try_recv().ok()
    }

    /// Drains every currently queued record.
    pub fn drain(&mut self) -> Vec<TraceRecord> {
        let mut out = Vec::new();
        while let Ok(r) = self.rx.try_recv() {
            out.push(r);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_error_counts_are_unbounded_across_history_eviction() {
        let hub = TraceHub::with_history_capacity("m", HashMap::new(), 2);
        for i in 0..5 {
            hub.emit(TraceEvent::ServiceFinished {
                invoke_id: format!("inv_{i}"),
                state: "work".to_owned(),
                src: "flaky_svc".to_owned(),
                ok: false,
                output: None,
                error: Some(format!("boom {i}")),
                duration_ms: 1,
            });
        }
        assert_eq!(hub.history().len(), 2);
        assert_eq!(hub.service_error_counts().get("flaky_svc"), Some(&5));
        assert_eq!(
            hub.service_error_samples().get("flaky_svc").map(String::as_str),
            Some("boom 0")
        );
    }
}
