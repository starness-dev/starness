use std::borrow::{Borrow, Cow};
use std::collections::HashMap;
use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use starness_ir::{
    ActionDef, AfterDef, EffectSpec, FinalOutput, InvokeDef, MachineDef, OutcomeDef, ServiceRef,
    StateId, StateKind, StateNodeDef, TransitionDef, ValueExpr,
};

/// Default upper bound on consecutive microsteps (`always` / internal / `on_done`) per macrostep.
pub const DEFAULT_MAX_MICROSTEPS: usize = 64;

/// Configuration options for [`Engine`](super::Engine).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    pub max_microsteps: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_microsteps: DEFAULT_MAX_MICROSTEPS,
        }
    }
}

/// Algebraic lifecycle state of an [`Engine`](super::Engine), making illegal combinations
/// (such as `Running` with an error, or `Unstarted` with a terminal output) unrepresentable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineLifecycle {
    Unstarted,
    Running,
    Done {
        #[serde(default)]
        output: Value,
    },
    Stopped {
        reason: StopReason,
    },
    Failed {
        error: String,
    },
}

impl EngineLifecycle {
    pub fn status(&self) -> MachineStatus {
        match self {
            Self::Unstarted | Self::Running => MachineStatus::Running,
            Self::Done { .. } => MachineStatus::Done,
            Self::Stopped { .. } => MachineStatus::Stopped,
            Self::Failed { .. } => MachineStatus::Error,
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn is_done(&self) -> bool {
        matches!(self, Self::Done { .. })
    }

    pub fn output(&self) -> &Value {
        static NULL_VALUE: Value = Value::Null;
        match self {
            Self::Done { output } => output,
            _ => &NULL_VALUE,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed { error } => Some(error.as_str()),
            Self::Stopped {
                reason: StopReason::Aborted { reason },
            } => Some(reason.as_str()),
            _ => None,
        }
    }

    pub fn stop_reason(&self) -> Option<&StopReason> {
        match self {
            Self::Stopped { reason } => Some(reason),
            _ => None,
        }
    }
}

/// Unique identifier for a scheduled `after` or delayed `raise` timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TimerId(pub u64);

/// Identifier for a dynamically spawned child actor.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChildId(pub String);

impl ChildId {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl AsRef<str> for ChildId {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

impl Borrow<str> for ChildId {
    fn borrow(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for ChildId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for ChildId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ChildId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Typed external event recorded by `emit_event(...)` actions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmittedEvent {
    pub event: String,
    pub payload: Value,
}

impl fmt::Display for EmittedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.event, self.payload)
    }
}

/// Typed log entry recorded by `log_action(...)` actions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    pub label: Option<String>,
    pub value: Value,
}

/// Lifecycle status of a running or terminated statechart instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineStatus {
    Running,
    Done,
    Stopped,
    Error,
}

impl MachineStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }
}

/// Non-normal stop cause explaining why an engine halted before reaching a final state or runtime error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Cancelled,
    Aborted { reason: String },
}

/// Typed error wrapper indicating a fatal harness abort that must halt the engine
/// without routing through `on_error` transitions (e.g. `ScenarioAbort`).
#[derive(Debug, Clone)]
pub struct FatalAbort(pub String);

impl fmt::Display for FatalAbort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FatalAbort {}

/// Provenance recorded in trace events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventOrigin {
    Init,
    External,
    Internal,
    Always,
    After,
    DoneState,
    DoneActor,
    ErrorActor,
}

/// Internal or external event processed by the statechart engine.
/// Each variant carries only its valid provenance fields, making illegal combinations
/// (e.g. an `External` event with a `TimerId` or a `DoneActor` without an owner) unrepresentable.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    Init,
    External {
        event_type: String,
        payload: Value,
    },
    Internal {
        event_type: String,
        payload: Value,
    },
    DelayedRaise {
        event_type: String,
        payload: Value,
        timer_id: TimerId,
    },
    Always,
    After {
        owner: NodeId,
        after_index: usize,
        timer_id: TimerId,
        event_type: String,
    },
    DoneState {
        owner: NodeId,
        event_type: String,
        output: Value,
    },
    DoneActor {
        owner: NodeId,
        ordinal: usize,
        token: Option<InvokeToken>,
        event_type: String,
        output: Value,
    },
    ErrorActor {
        owner: NodeId,
        ordinal: usize,
        token: Option<InvokeToken>,
        event_type: String,
        error: String,
    },
}

impl EngineEvent {
    pub fn init() -> Self {
        Self::Init
    }

    pub fn external(event_type: impl Into<String>, payload: Value) -> Self {
        Self::External {
            event_type: event_type.into(),
            payload,
        }
    }

    pub fn internal(event_type: impl Into<String>, payload: Value) -> Self {
        Self::Internal {
            event_type: event_type.into(),
            payload,
        }
    }

    pub fn delayed_raise(
        timer_id: TimerId,
        event_type: impl Into<String>,
        payload: Value,
    ) -> Self {
        Self::DelayedRaise {
            event_type: event_type.into(),
            payload,
            timer_id,
        }
    }

    pub fn always() -> Self {
        Self::Always
    }

    pub fn after(
        owner: NodeId,
        after_index: usize,
        timer_id: TimerId,
        state_id: &str,
        delay_ms: f64,
    ) -> Self {
        let ms_label = if delay_ms.fract() == 0.0 {
            format!("{}", delay_ms as u64)
        } else {
            format!("{delay_ms}")
        };
        Self::After {
            owner,
            after_index,
            timer_id,
            event_type: format!("starness.after.{ms_label}.{state_id}"),
        }
    }

    pub fn done_state_with_output(owner: NodeId, state_id: &str, output: Value) -> Self {
        Self::DoneState {
            owner,
            event_type: format!("starness.done.state.{state_id}"),
            output,
        }
    }

    pub fn done_actor(owner: NodeId, ordinal: usize, invoke_id: &str, output: Value) -> Self {
        Self::DoneActor {
            owner,
            ordinal,
            token: None,
            event_type: format!("starness.done.actor.{invoke_id}"),
            output,
        }
    }

    pub fn error_actor(owner: NodeId, ordinal: usize, invoke_id: &str, error: String) -> Self {
        Self::ErrorActor {
            owner,
            ordinal,
            token: None,
            event_type: format!("starness.error.actor.{invoke_id}"),
            error,
        }
    }

    pub fn with_invoke_token(mut self, invoke_token: InvokeToken) -> Self {
        match &mut self {
            Self::DoneActor { token, .. } | Self::ErrorActor { token, .. } => {
                *token = Some(invoke_token);
            }
            _ => {}
        }
        self
    }

    pub fn event_type(&self) -> &str {
        match self {
            Self::Init => "starness.init",
            Self::Always => "",
            Self::External { event_type, .. }
            | Self::Internal { event_type, .. }
            | Self::DelayedRaise { event_type, .. }
            | Self::After { event_type, .. }
            | Self::DoneState { event_type, .. }
            | Self::DoneActor { event_type, .. }
            | Self::ErrorActor { event_type, .. } => event_type.as_str(),
        }
    }

    pub fn payload(&self) -> Cow<'_, Value> {
        static NULL_VALUE: Value = Value::Null;
        match self {
            Self::Init | Self::Always | Self::After { .. } => Cow::Borrowed(&NULL_VALUE),
            Self::External { payload, .. }
            | Self::Internal { payload, .. }
            | Self::DelayedRaise { payload, .. } => Cow::Borrowed(payload),
            Self::DoneState { output, .. } | Self::DoneActor { output, .. } => {
                let mut map = serde_json::Map::new();
                map.insert("output".to_owned(), output.clone());
                Cow::Owned(Value::Object(map))
            }
            Self::ErrorActor { error, .. } => {
                let mut map = serde_json::Map::new();
                map.insert("error".to_owned(), Value::String(error.clone()));
                Cow::Owned(Value::Object(map))
            }
        }
    }

    pub fn origin(&self) -> EventOrigin {
        match self {
            Self::Init => EventOrigin::Init,
            Self::External { .. } => EventOrigin::External,
            Self::Internal { .. } | Self::DelayedRaise { .. } => EventOrigin::Internal,
            Self::Always => EventOrigin::Always,
            Self::After { .. } => EventOrigin::After,
            Self::DoneState { .. } => EventOrigin::DoneState,
            Self::DoneActor { .. } => EventOrigin::DoneActor,
            Self::ErrorActor { .. } => EventOrigin::ErrorActor,
        }
    }
}

/// Live observable state published by [`StarnessActor`](crate::StarnessActor) over `tokio::sync::watch`.
#[derive(Debug, Clone, PartialEq)]
pub struct ActorView {
    pub state_ids: Vec<String>,
    pub lifecycle: EngineLifecycle,
    pub in_flight_invokes: usize,
}

impl ActorView {
    pub fn status(&self) -> MachineStatus {
        self.lifecycle.status()
    }

    pub fn output(&self) -> &Value {
        self.lifecycle.output()
    }

    pub fn error(&self) -> Option<&str> {
        self.lifecycle.error()
    }

    pub fn stop_reason(&self) -> Option<&StopReason> {
        self.lifecycle.stop_reason()
    }

    pub fn is_done(&self) -> bool {
        self.lifecycle.is_done()
    }
}

/// Algebraic deadline for a persisted timer or delayed raise.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimerDeadline {
    /// Virtual/simulated clock: relative milliseconds remaining.
    RelativeMs { remaining_ms: f64 },
    /// Real wall-clock: absolute Unix epoch milliseconds when the timer fires.
    WallEpochMs { due_at_epoch_ms: i64 },
}

impl TimerDeadline {
    /// Resolves this deadline to non-negative relative milliseconds remaining.
    pub fn remaining_ms(self, wall_now_ms: Option<i64>) -> f64 {
        match self {
            Self::RelativeMs { remaining_ms } => {
                if remaining_ms.is_finite() {
                    remaining_ms.max(0.0)
                } else {
                    0.0
                }
            }
            Self::WallEpochMs { due_at_epoch_ms } => match wall_now_ms {
                Some(now) => (due_at_epoch_ms.saturating_sub(now) as f64).max(0.0),
                None => 0.0,
            },
        }
    }
}

/// Persisted `after` timer deadline captured in [`EngineSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedTimer {
    pub owner_state: String,
    pub after_index: usize,
    pub deadline: TimerDeadline,
}

/// Persisted delayed `raise` / `sendTo(self)` event captured in [`EngineSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedRaise {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_id: Option<String>,
    pub event: String,
    #[serde(default)]
    pub payload: Value,
    pub deadline: TimerDeadline,
}

/// Full resumable snapshot produced and consumed by the owned engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub active_states: Vec<String>,
    #[serde(default)]
    pub history: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub deep_history: HashMap<String, Vec<String>>,
    pub context: Value,
    pub lifecycle: EngineLifecycle,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_timers: Vec<PersistedTimer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_raises: Vec<PersistedRaise>,
}

impl EngineSnapshot {
    pub fn status(&self) -> MachineStatus {
        self.lifecycle.status()
    }

    pub fn output(&self) -> &Value {
        self.lifecycle.output()
    }

    pub fn error(&self) -> Option<&str> {
        self.lifecycle.error()
    }

    pub fn stop_reason(&self) -> Option<&StopReason> {
        self.lifecycle.stop_reason()
    }

    pub fn is_done(&self) -> bool {
        self.lifecycle.is_done()
    }

    /// Returns the earliest `WallEpochMs` deadline across `pending_timers` and `pending_raises`,
    /// ignoring simulated `RelativeMs` deadlines.
    pub fn next_wake_at_epoch_ms(&self) -> Option<i64> {
        earliest_wall_epoch_ms(&self.pending_timers, &self.pending_raises)
    }
}

/// Computes the earliest absolute `WallEpochMs` wakeup across pending `after` timers and delayed raises.
pub fn earliest_wall_epoch_ms(
    pending_timers: &[PersistedTimer],
    pending_raises: &[PersistedRaise],
) -> Option<i64> {
    pending_timers
        .iter()
        .map(|t| t.deadline)
        .chain(pending_raises.iter().map(|r| r.deadline))
        .filter_map(|d| match d {
            TimerDeadline::WallEpochMs { due_at_epoch_ms } => Some(due_at_epoch_ms),
            TimerDeadline::RelativeMs { .. } => None,
        })
        .min()
}

/// Summary of one processed event / macrostep.
#[derive(Debug, Clone, PartialEq)]
pub struct StepReport {
    pub actions: Vec<String>,
    pub changed: bool,
    pub unhandled: bool,
}

/// Unique token identifying one live service invocation instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvokeToken(pub u64);

/// Descriptor emitted when entering a state that declares an `invoke`.
#[derive(Debug, Clone)]
pub struct InvokeSpec {
    pub token: InvokeToken,
    pub owner_node: NodeId,
    pub ordinal: usize,
    pub invoke_id: String,
    pub state_key: String,
    pub service_name: String,
    pub effect: EffectSpec,
    pub auto_forward: bool,
    pub branch_name: Option<String>,
    pub context_snapshot: Value,
}

/// Descriptor emitted when executing [`ActionDef::SpawnChild`].
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub token: InvokeToken,
    pub id: ChildId,
    pub src: ServiceRef,
    pub input: ValueExpr,
    pub auto_forward: bool,
    pub context_snapshot: Value,
}

/// Side effects produced by a macrostep for the sync or async driver to perform.
#[derive(Debug, Default)]
pub struct StepEffects {
    pub start_invokes: Vec<InvokeSpec>,
    pub cancel_invokes: Vec<InvokeToken>,
    pub spawn_children: Vec<SpawnSpec>,
    pub stop_children: Vec<ChildId>,
}

/// Dense index into [`IrGraph::nodes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub usize);

#[derive(Debug, Clone)]
pub struct IrNode {
    pub id: NodeId,
    pub key: StateId,
    pub path: Vec<StateId>,
    pub dotted_rel: String,
    pub dotted_full: String,
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub depth: usize,
    pub is_compound: bool,
    pub is_parallel: bool,
    pub is_final: bool,
    pub is_history: bool,
    pub history_deep: bool,
    pub history_default_target: Option<StateId>,
    pub initial_child: Option<NodeId>,
    pub tags: Vec<String>,
    pub entry: Vec<ActionDef>,
    pub exit: Vec<ActionDef>,
    pub on: Vec<TransitionDef>,
    pub always: Vec<OutcomeDef>,
    pub after: Vec<AfterDef>,
    pub on_done: Vec<OutcomeDef>,
    pub invoke: Vec<InvokeDef>,
    pub final_output: Option<FinalOutput>,
}

/// Pre-indexed read-only view of a [`MachineDef`] enabling O(1) parent/LCA/target lookups
/// without mutating the source IR.
#[derive(Debug, Clone)]
pub struct IrGraph {
    pub machine_id: String,
    pub root_initial: StateId,
    pub root_context: Value,
    pub root_output: Option<Value>,
    pub nodes: Vec<IrNode>,
    pub root_children: Vec<NodeId>,
    by_state_id: HashMap<StateId, Vec<NodeId>>,
    by_rel_path: HashMap<String, NodeId>,
}

impl IrGraph {
    pub fn from_ir(ir: &MachineDef) -> Self {
        let mut graph = Self {
            machine_id: ir.id.clone(),
            root_initial: ir.initial.clone(),
            root_context: ir.context.clone(),
            root_output: ir.output.clone(),
            nodes: Vec::new(),
            root_children: Vec::new(),
            by_state_id: HashMap::new(),
            by_rel_path: HashMap::new(),
        };
        let mut root_children = Vec::new();
        graph.build_map(&ir.states, None, &[], 1, &mut root_children);
        graph.root_children = root_children;
        graph
    }

    fn build_map(
        &mut self,
        states: &IndexMap<StateId, StateNodeDef>,
        parent: Option<NodeId>,
        parent_path: &[StateId],
        depth: usize,
        out_children: &mut Vec<NodeId>,
    ) {
        for (state_id, node) in states {
            let id = NodeId(self.nodes.len());
            let mut path = parent_path.to_vec();
            path.push(state_id.clone());
            let dotted_rel = path
                .iter()
                .map(StateId::as_str)
                .collect::<Vec<_>>()
                .join(".");
            let dotted_full = format!("{}.{}", self.machine_id, dotted_rel);

            let (is_compound, is_parallel, is_final, is_history, history_deep, history_default) =
                match &node.kind {
                    StateKind::Atomic(_) => (false, false, false, false, false, None),
                    StateKind::Compound { .. } => (true, false, false, false, false, None),
                    StateKind::Parallel { .. } => (false, true, false, false, false, None),
                    StateKind::Final { .. } => (false, false, true, false, false, None),
                    StateKind::History {
                        deep,
                        default_target,
                    } => (false, false, false, true, *deep, default_target.clone()),
                };

            self.by_state_id.entry(state_id.clone()).or_default().push(id);
            self.by_rel_path.insert(dotted_rel.clone(), id);

            self.nodes.push(IrNode {
                id,
                key: state_id.clone(),
                path: path.clone(),
                dotted_rel,
                dotted_full,
                parent,
                children: Vec::new(),
                depth,
                is_compound,
                is_parallel,
                is_final,
                is_history,
                history_deep,
                history_default_target: history_default,
                initial_child: None,
                tags: node.tags.clone(),
                entry: node.entry().to_vec(),
                exit: node.exit().to_vec(),
                on: node.on().to_vec(),
                always: node.always().to_vec(),
                after: node.after().to_vec(),
                on_done: node.on_done().to_vec(),
                invoke: node.invoke().to_vec(),
                final_output: node.final_output().cloned(),
            });
            out_children.push(id);

            let mut child_ids = Vec::new();
            let initial_child = match &node.kind {
                StateKind::Compound {
                    initial, states, ..
                } => {
                    self.build_map(states, Some(id), &path, depth + 1, &mut child_ids);
                    child_ids
                        .iter()
                        .copied()
                        .find(|cid| &self.nodes[cid.0].key == initial)
                }
                StateKind::Parallel { states, .. } => {
                    self.build_map(states, Some(id), &path, depth + 1, &mut child_ids);
                    None
                }
                StateKind::Atomic(_) | StateKind::Final { .. } | StateKind::History { .. } => None,
            };

            self.nodes[id.0].children = child_ids;
            self.nodes[id.0].initial_child = initial_child;
        }
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> &IrNode {
        &self.nodes[id.0]
    }

    pub fn root_initial_node(&self) -> Option<NodeId> {
        self.root_children
            .iter()
            .copied()
            .find(|id| self.nodes[id.0].key == self.root_initial)
            .or_else(|| self.resolve_state_id(&self.root_initial))
    }

    pub fn resolve_state_id(&self, state_id: &StateId) -> Option<NodeId> {
        self.by_state_id
            .get(state_id)
            .and_then(|v| v.first().copied())
    }

    pub fn resolve_rel_path(&self, rel_path: &str) -> Option<NodeId> {
        self.by_rel_path.get(rel_path).copied()
    }

    /// Resolves a target `StateId` scoped relative to `scope`:
    /// dotted path (`r2.idle` / `#machine.r2.idle`) -> own children -> siblings ->
    /// ancestor children -> root children -> unique global fallback.
    pub fn resolve_target(&self, scope: NodeId, target: &StateId) -> Option<NodeId> {
        let trimmed = target.as_str().strip_prefix('#').unwrap_or(target.as_str());
        if trimmed.contains('.') {
            let rel = starness_ir::StatePath::parse(trimmed)
                .strip_machine_prefix(&self.machine_id)
                .as_dotted();
            return self.by_rel_path.get(&rel).copied();
        }
        let key = StateId::new(trimmed);
        let mut cursor = Some(scope);
        while let Some(node_id) = cursor {
            if let Some(child) = self.nodes[node_id.0]
                .children
                .iter()
                .copied()
                .find(|cid| self.nodes[cid.0].key == key)
            {
                return Some(child);
            }
            cursor = self.nodes[node_id.0].parent;
        }
        self.root_children
            .iter()
            .copied()
            .find(|cid| self.nodes[cid.0].key == key)
            .or_else(|| {
                self.by_state_id
                    .get(&key)
                    .and_then(|v| (v.len() == 1).then_some(v[0]))
            })
    }

    pub fn is_descendant(&self, node: NodeId, ancestor: NodeId) -> bool {
        let mut cursor = self.nodes[node.0].parent;
        while let Some(p) = cursor {
            if p == ancestor {
                return true;
            }
            cursor = self.nodes[p.0].parent;
        }
        false
    }

    /// Lowest common compound ancestor (LCCA) of `a` and `b` (`None` represents machine root).
    /// Per W3C SCXML Appendix D, a `Parallel` state is never a transition domain for cross-region
    /// transitions so all orthogonal regions are exited and re-entered together.
    pub fn find_lcca(&self, a: NodeId, b: NodeId) -> Option<NodeId> {
        let mut ancestors_a = Vec::new();
        let mut cur = self.nodes[a.0].parent;
        while let Some(p) = cur {
            if self.nodes[p.0].is_compound {
                ancestors_a.push(p);
            }
            cur = self.nodes[p.0].parent;
        }
        let mut cur_b = self.nodes[b.0].parent;
        while let Some(p) = cur_b {
            if self.nodes[p.0].is_compound && ancestors_a.contains(&p) {
                return Some(p);
            }
            cur_b = self.nodes[p.0].parent;
        }
        None
    }

    /// Lowest common compound ancestor (LCCA) of `nodes` (`None` represents machine root).
    pub fn find_lcca_many(&self, nodes: &[NodeId]) -> Option<NodeId> {
        let (&first, rest) = nodes.split_first()?;
        let mut cur = self.nodes[first.0].parent;
        while let Some(p) = cur {
            if self.nodes[p.0].is_compound
                && rest.iter().all(|&other| self.is_descendant(other, p))
            {
                return Some(p);
            }
            cur = self.nodes[p.0].parent;
        }
        None
    }

    /// Proper lowest common ancestor of `a` and `b` (`None` represents machine root).
    pub fn proper_lca(&self, a: NodeId, b: NodeId) -> Option<NodeId> {
        let mut ancestors_a = Vec::new();
        let mut cur = self.nodes[a.0].parent;
        while let Some(p) = cur {
            ancestors_a.push(p);
            cur = self.nodes[p.0].parent;
        }
        let mut cur_b = self.nodes[b.0].parent;
        while let Some(p) = cur_b {
            if ancestors_a.contains(&p) {
                return Some(p);
            }
            cur_b = self.nodes[p.0].parent;
        }
        None
    }
}
