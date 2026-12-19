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
//! Services report streaming output with [`report_progress`]. The built-in `@starness/acp`,
//! `@starness/exec`, and `@starness/http` drivers already do; custom
//! [`HostCallbacks`](crate::HostCallbacks) services can call it too. It is a cheap no-op when the
//! current service is not being traced.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde_json::Value;
use starness_ir::{
    BUDGET_EXCEEDED_EVENT, BUDGET_WARNING_EVENT, BillingMode, BudgetDef, CostSource, TokenUsage,
    UsageTotals,
};
use tokio::sync::mpsc;
use xstate_statemachine::core::engine::{ActiveState, StepReport};
use xstate_statemachine::core::{DynContext, Error as XStateError, Event, Machine, Observer};

use crate::usage::{BudgetCheckOutcome, BudgetViolation, UsageReport, UsageSample, UsageTracker};

/// Callback invoked by [`TraceHub`] to raise built-in budget events into the running statechart.
pub type BudgetEventSink = Arc<dyn Fn(String, Value) + Send + Sync>;

/// Number of records a [`TraceHub`] keeps for replay to late subscribers.
pub const DEFAULT_HISTORY_CAPACITY: usize = 10_000;

/// Key of the metadata envelope wrapped around every `invoke` input at compile time.
pub(crate) const INVOKE_ENVELOPE_KEY: &str = "__starness_invoke__";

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
    /// Event type, e.g. `"APPROVED"` or `"xstate.done.actor.planner"`.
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
        billing: BillingMode,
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
    final_outputs: HashMap<String, Value>,
    usage_tracker: Arc<UsageTracker>,
    budget_event_sink: Mutex<Option<BudgetEventSink>>,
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
        Self::with_final_outputs(machine_id, action_labels, HashMap::new(), history_cap)
    }

    /// Creates a hub with both `action_labels` and top-level `final_state(output = ...)` fallbacks.
    pub fn with_final_outputs(
        machine_id: impl Into<String>,
        action_labels: HashMap<String, String>,
        final_outputs: HashMap<String, Value>,
        history_cap: usize,
    ) -> Arc<Self> {
        Self::with_instance_context(
            machine_id,
            None,
            0,
            action_labels,
            final_outputs,
            history_cap,
        )
    }

    /// Creates a hub optionally scoped to a specific `instance_id` and starting sequence offset.
    pub fn with_instance_context(
        machine_id: impl Into<String>,
        instance_id: Option<String>,
        base_seq: u64,
        action_labels: HashMap<String, String>,
        final_outputs: HashMap<String, Value>,
        history_cap: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            machine_id: machine_id.into(),
            instance_id,
            parent_invoke_id: None,
            machine_path: None,
            parent_hub: None,
            started: Instant::now(),
            action_labels,
            final_outputs,
            usage_tracker: Arc::new(UsageTracker::with_parent(None, current_usage_tracker())),
            budget_event_sink: Mutex::new(None),
            inner: Arc::new(Mutex::new(HubInner {
                seq: base_seq,
                history: VecDeque::new(),
                history_cap,
                subscribers: Vec::new(),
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
        final_outputs: HashMap<String, Value>,
    ) -> Arc<Self> {
        let child_id = child_machine_id.into();
        let mut path = parent
            .machine_path
            .clone()
            .unwrap_or_else(|| vec![parent.machine_id.clone()]);
        path.push(child_id.clone());
        Arc::new(Self {
            machine_id: child_id,
            instance_id: parent.instance_id.clone(),
            parent_invoke_id: Some(parent_invoke_id.into()),
            machine_path: Some(path),
            parent_hub: Some(Arc::clone(parent)),
            started: parent.started,
            action_labels,
            final_outputs,
            usage_tracker: Arc::new(UsageTracker::with_parent(
                None,
                Some(Arc::clone(&parent.usage_tracker)),
            )),
            budget_event_sink: Mutex::new(None),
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

    /// Applies (or merges stricter) budget limits onto this run's [`UsageTracker`].
    pub fn apply_budget(&self, budget: &BudgetDef) {
        self.usage_tracker.apply_budget_override(budget);
    }

    /// Registers a sink used to raise `starness.budget.warning` / `starness.budget.exceeded` events.
    pub fn set_budget_event_sink(&self, sink: BudgetEventSink) {
        let mut guard = self
            .budget_event_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(sink);
    }

    fn raise_budget_event(&self, event_type: &str, payload: Value) {
        let sink = self
            .budget_event_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(cb) = sink {
            cb(event_type.to_owned(), payload);
        }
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

/// Engine observer translating `xstate-core` lifecycle hooks into [`TraceRecord`]s.
pub(crate) struct TraceObserver {
    hub: Arc<TraceHub>,
    last_states: Mutex<Vec<String>>,
}

impl TraceObserver {
    pub(crate) fn new(hub: Arc<TraceHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            last_states: Mutex::new(Vec::new()),
        })
    }

    fn swap_states(&self, next: &[String]) -> Vec<String> {
        let mut guard = self
            .last_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::replace(&mut *guard, next.to_vec())
    }
}

fn event_info(event: &Event) -> TraceEventInfo {
    TraceEventInfo {
        event_type: event.ty.to_string(),
        payload: event.payload.clone(),
        origin: serde_json::to_value(event.origin).unwrap_or(Value::Null),
    }
}

impl Observer<DynContext> for TraceObserver {
    fn on_start(&self, machine: &Machine, state: &ActiveState<DynContext>, report: &StepReport) {
        let states = self.hub.strip_machine_prefix(state.leaf_ids(machine));
        self.swap_states(&states);
        self.hub.emit(TraceEvent::Started {
            states,
            actions: self.hub.label_actions(report.actions.iter().map(|a| &**a)),
            context: state.context().clone(),
            status: state.status().as_str().to_owned(),
        });
    }

    fn on_event(
        &self,
        machine: &Machine,
        event: &Event,
        report: &StepReport,
        state: &ActiveState<DynContext>,
    ) {
        let to = self.hub.strip_machine_prefix(state.leaf_ids(machine));
        let from = self.swap_states(&to);
        let mut output = state.output().clone();
        if output.is_null() && state.status() == xstate_statemachine::core::Status::Done {
            for st in &to {
                if let Some(leaf_out) = self.hub.final_outputs.get(st) {
                    output = leaf_out.clone();
                    break;
                }
            }
        }
        self.hub.emit(TraceEvent::Transition {
            event: event_info(event),
            from,
            to,
            actions: self.hub.label_actions(report.actions.iter().map(|a| &**a)),
            changed: report.changed,
            unhandled: report.unhandled,
            context: state.context().clone(),
            status: state.status().as_str().to_owned(),
            output,
            error: state.error().map(str::to_owned),
        });
    }

    fn on_event_dropped(&self, _machine: &Machine, event: &Event, reason: &'static str) {
        self.hub.emit(TraceEvent::EventDropped {
            event_type: event.ty.to_string(),
            reason: reason.to_owned(),
        });
    }

    fn on_error(&self, _machine: &Machine, error: &XStateError) {
        self.hub.emit(TraceEvent::Error {
            message: error.to_string(),
        });
    }

    fn on_stop(&self, machine: &Machine, state: &ActiveState<DynContext>) {
        self.hub.emit(TraceEvent::Stopped {
            states: self.hub.strip_machine_prefix(state.leaf_ids(machine)),
            status: state.status().as_str().to_owned(),
        });
    }
}

/// Identity of one `invoke`, recovered from the compile-time input envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvokeMeta {
    pub invoke_id: String,
    pub state: String,
    pub src: String,
    pub ordinal: usize,
}

/// Splits a raw service input into its invoke metadata (if present) and the user's input.
pub(crate) fn split_invoke_envelope(raw: &Value, src: &str) -> (Option<InvokeMeta>, Value) {
    if let Value::Object(map) = raw
        && let Some(Value::Object(meta)) = map.get(INVOKE_ENVELOPE_KEY)
    {
        let invoke_id = meta
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(src)
            .to_owned();
        let state = meta
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let ordinal = meta
            .get("ordinal")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        let inner = map.get("input").cloned().unwrap_or(Value::Null);
        return (
            Some(InvokeMeta {
                invoke_id,
                state,
                src: src.to_owned(),
                ordinal,
            }),
            inner,
        );
    }
    (None, raw.clone())
}

/// Active service scope: where [`report_progress`] chunks are delivered.
#[derive(Clone)]
pub(crate) struct ServiceScope {
    pub hub: Arc<TraceHub>,
    pub meta: InvokeMeta,
    redactions: Arc<Mutex<Vec<(SecretString, String)>>>,
}

impl ServiceScope {
    pub(crate) fn new(hub: Arc<TraceHub>, meta: InvokeMeta) -> Self {
        Self {
            hub,
            meta,
            redactions: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn register_redaction(&self, needle: SecretString, placeholder: &str) {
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

    fn scrub_text(&self, text: &str) -> String {
        let guard = self
            .redactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::builtins::secrets::scrub_with_entries(text, &guard)
    }

    fn scrub_json(&self, val: &Value) -> Value {
        let guard = self
            .redactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::builtins::secrets::scrub_json_with_entries(val, &guard)
    }

    pub(crate) fn started(&self, input: &Value) {
        self.hub.emit(TraceEvent::ServiceStarted {
            invoke_id: self.meta.invoke_id.clone(),
            state: self.meta.state.clone(),
            src: self.meta.src.clone(),
            input: self.scrub_json(input),
        });
    }

    pub(crate) fn finished(&self, result: Result<&Value, String>, started: Instant) {
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (ok, output, error) = match result {
            Ok(v) => (true, Some(self.scrub_json(v)), None),
            Err(e) => (false, None, Some(self.scrub_text(&e))),
        };
        self.hub.emit(TraceEvent::ServiceFinished {
            invoke_id: self.meta.invoke_id.clone(),
            state: self.meta.state.clone(),
            src: self.meta.src.clone(),
            ok,
            output,
            error,
            duration_ms,
        });
    }

    fn progress(&self, stream: ProgressKind, chunk: String) {
        self.hub.emit(TraceEvent::ServiceProgress {
            invoke_id: self.meta.invoke_id.clone(),
            state: self.meta.state.clone(),
            src: self.meta.src.clone(),
            stream,
            chunk: self.scrub_text(&chunk),
        });
    }
}

/// Registers a secret redaction pair (`raw_secret` -> `<secret:NAME>`) on the active [`ServiceScope`].
pub(crate) fn register_scope_redaction(raw_secret: SecretString, placeholder: &str) {
    if let Some(scope) = current_scope() {
        scope.register_redaction(raw_secret, placeholder);
    }
}

tokio::task_local! {
    static ASYNC_SCOPE: ServiceScope;
}

thread_local! {
    static SYNC_SCOPE: RefCell<Option<ServiceScope>> = const { RefCell::new(None) };
}

/// Runs `fut` with `scope` as the current service scope for [`report_progress`].
pub(crate) async fn with_async_scope<F: std::future::Future>(scope: ServiceScope, fut: F) -> F::Output {
    ASYNC_SCOPE.scope(scope, fut).await
}

/// Runs `f` with `scope` as the current service scope for [`report_progress`] on this thread.
pub(crate) fn with_sync_scope<R>(scope: ServiceScope, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<ServiceScope>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            SYNC_SCOPE.with(|s| *s.borrow_mut() = prev);
        }
    }
    let prev = SYNC_SCOPE.with(|s| s.borrow_mut().replace(scope));
    let _reset = Reset(prev);
    f()
}

pub(crate) fn current_scope() -> Option<ServiceScope> {
    ASYNC_SCOPE
        .try_with(Clone::clone)
        .ok()
        .or_else(|| SYNC_SCOPE.with(|s| s.borrow().clone()))
}

/// Returns `true` when called from inside a traced service, so callers can skip
/// building progress strings that nobody will see.
pub fn progress_enabled() -> bool {
    ASYNC_SCOPE.try_with(|_| ()).is_ok() || SYNC_SCOPE.with(|s| s.borrow().is_some())
}

/// Reports one chunk of streaming output from the currently running service.
///
/// Call this from inside a service registered with
/// [`HostCallbacks::on_async_service`](crate::HostCallbacks::on_async_service) or
/// [`HostCallbacks::on_sync_service`](crate::HostCallbacks::on_sync_service). Outside a traced
/// service (or from a task spawned with `tokio::spawn`, which does not inherit the scope) it
/// does nothing.
pub fn report_progress(stream: ProgressKind, chunk: impl Into<String>) {
    if let Some(scope) = current_scope() {
        scope.progress(stream, chunk.into());
    }
}

/// Returns the parent [`UsageTracker`] if currently executing inside a traced service scope.
pub(crate) fn current_usage_tracker() -> Option<Arc<UsageTracker>> {
    current_scope().map(|scope| Arc::clone(scope.hub.usage_tracker()))
}

/// Pre-call budget gate checked by `@starness/llm`, `@starness/decide`, and `@starness/acp`.
///
/// Always returns `Ok(())` when no hard budget cap has been exceeded (including reporting-only mode).
pub fn check_budget_before_invoke() -> anyhow::Result<()> {
    if let Some(scope) = current_scope() {
        scope.hub.usage_tracker().check_before_invoke()?;
    }
    Ok(())
}

/// Checks whether an in-flight incremental usage update (e.g. ACP `usage_update`) crosses a hard cap.
pub fn check_streaming_budget(
    incremental_tokens: u64,
    incremental_metered_usd: f64,
) -> Option<BudgetViolation> {
    current_scope().and_then(|scope| {
        scope
            .hub
            .usage_tracker()
            .check_streaming_cap(incremental_tokens, incremental_metered_usd)
    })
}

/// Records one call's normalized token & cost usage into the active run's [`UsageTracker`] and
/// [`TraceHub`], raising budget warning/exceeded events or failing if a hard budget is crossed.
pub fn report_usage(sample: UsageSample) -> anyhow::Result<()> {
    let Some(scope) = current_scope() else {
        return Ok(());
    };
    let (totals, outcome, unpriced_warn) = scope.hub.usage_tracker().record_local(
        &scope.meta.invoke_id,
        &scope.meta.state,
        &scope.meta.src,
        sample.clone(),
    );
    scope.hub.emit(TraceEvent::UsageRecorded {
        invoke_id: scope.meta.invoke_id.clone(),
        state: scope.meta.state.clone(),
        src: scope.meta.src.clone(),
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
        scope.progress(ProgressKind::Log, warn_msg);
    }

    let mut hard_fail: Option<String> = None;
    let mut handle_outcome = |hub: &TraceHub, totals: &UsageTotals, outcome: BudgetCheckOutcome| {
        match outcome {
            BudgetCheckOutcome::Ok => {}
            BudgetCheckOutcome::Warning(v) => {
                scope.progress(ProgressKind::Log, v.message.clone());
                hub.raise_budget_event(
                    BUDGET_WARNING_EVENT,
                    serde_json::json!({
                        "metric": v.metric,
                        "limit": v.limit,
                        "actual": v.actual,
                        "message": v.message,
                        "totals": totals,
                    }),
                );
            }
            BudgetCheckOutcome::ExceededEvent(v) => {
                scope.progress(ProgressKind::Log, v.message.clone());
                hub.raise_budget_event(
                    BUDGET_EXCEEDED_EVENT,
                    serde_json::json!({
                        "metric": v.metric,
                        "limit": v.limit,
                        "actual": v.actual,
                        "message": v.message,
                        "totals": totals,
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

    handle_outcome(&scope.hub, &totals, outcome);

    // Roll up usage to every ancestor TraceHub so parent budgets accumulate and fire
    // warning/exceeded events on the parent actor immediately.
    let mut ancestor = scope.hub.parent_hub.as_ref().map(Arc::clone);
    while let Some(parent_hub) = ancestor {
        let (p_totals, p_outcome, _) = parent_hub.usage_tracker().record_local(
            &scope.meta.invoke_id,
            &scope.meta.state,
            &scope.meta.src,
            sample.clone(),
        );
        handle_outcome(&parent_hub, &p_totals, p_outcome);
        ancestor = parent_hub.parent_hub.as_ref().map(Arc::clone);
    }

    if let Some(msg) = hard_fail {
        Err(anyhow::anyhow!("{msg}"))
    } else {
        Ok(())
    }
}
