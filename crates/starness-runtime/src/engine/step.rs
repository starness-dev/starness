use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde_json::Value;
use starness_ir::{
    ActionDef, AssignRef, DelayRef, EmitPayload, FinalOutput, GuardRef, OutcomeDef, SendTarget,
    StateId, TransitionKind,
};

use super::clock::EngineClock;
use super::types::{
    ActorView, ChildId, EmittedEvent, EngineConfig, EngineEvent, EngineLifecycle, EngineSnapshot,
    FatalAbort, InvokeSpec, InvokeToken, IrGraph, LogEntry, MachineStatus, NodeId, PersistedRaise,
    PersistedTimer, SpawnSpec, StepEffects, StepReport, StopReason, TimerDeadline, TimerId,
};
use crate::ChartRuntimeError;

/// Evaluation hooks invoked by the pure macrostep kernel for host callbacks and Starlark slots.
pub trait EngineHost {
    fn eval_guard_named(
        &self,
        name: &str,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError>;

    fn eval_guard_slot(
        &self,
        slot: starness_ir::CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError>;

    fn eval_assign_slot(
        &self,
        slot: starness_ir::CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError>;

    fn eval_action_named(
        &self,
        name: &str,
        ctx: &mut Value,
        event: &EngineEvent,
    ) -> Result<(), ChartRuntimeError>;

    fn eval_emit_slot(
        &self,
        slot: starness_ir::CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError>;

    fn eval_delay_named(
        &self,
        name: &str,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError>;

    fn eval_delay_slot(
        &self,
        slot: starness_ir::CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError>;

    fn eval_final_output_slot(
        &self,
        state_key: &str,
        slot: starness_ir::CallableId,
        ctx: &Value,
    ) -> Result<Value, ChartRuntimeError>;

    fn on_emitted(&self, event: &str, payload: &Value);
    fn on_send_to(&self, target: &SendTarget, event: &str, payload: &Value);
}

#[derive(Debug, Clone)]
enum TimerKind {
    After {
        owner: NodeId,
        after_index: usize,
        state_id: String,
        delay_ms: f64,
    },
    Raise {
        event: String,
        payload: Value,
    },
}

#[derive(Debug, Clone)]
struct PendingTimer {
    id: TimerId,
    due_ms: f64,
    wall_due_epoch_ms: Option<i64>,
    owner_node: Option<NodeId>,
    send_id: Option<String>,
    kind: TimerKind,
}

/// Matches an event pattern against an incoming event type:
/// - Exact match: `"foo.bar"` matches `"foo.bar"`
/// - Prefix wildcard: `"foo.*"` matches `"foo.bar"`, `"foo.bar.baz"`
/// - Catch-all wildcard: `"*"` matches any event type
pub fn event_matches(pattern: &str, event_type: &str) -> bool {
    event_match_specificity(pattern, event_type).is_some()
}

/// Returns `(tier, prefix_len)` where higher is more specific:
/// exact `(2, len)` > longest prefix `(1, prefix_len)` > catch-all `(0, 0)`.
fn event_match_specificity(pattern: &str, event_type: &str) -> Option<(u8, usize)> {
    if pattern == event_type {
        return Some((2, pattern.len()));
    }
    if pattern == "*" {
        return Some((0, 0));
    }
    if let Some(prefix) = pattern.strip_suffix(".*")
        && !prefix.is_empty()
        && event_type.len() > prefix.len()
        && event_type.starts_with(prefix)
        && event_type.as_bytes()[prefix.len()] == b'.'
    {
        return Some((1, prefix.len()));
    }
    None
}

#[derive(Debug, Clone)]
struct SelectedTransition {
    source: NodeId,
    targets: Vec<NodeId>,
    reenter: bool,
    assign: Option<AssignRef>,
    actions: Vec<ActionDef>,
}

/// Pure Harel statechart macrostep engine executing directly over [`IrGraph`].
pub struct Engine {
    graph: Arc<IrGraph>,
    clock: Arc<dyn EngineClock>,
    config: EngineConfig,
    lifecycle: EngineLifecycle,
    context: Value,
    active: HashSet<NodeId>,
    shallow_history: HashMap<NodeId, Vec<NodeId>>,
    deep_history: HashMap<NodeId, Vec<NodeId>>,
    emitted: Vec<EmittedEvent>,
    logs: Vec<LogEntry>,
    pending_timers: Vec<PendingTimer>,
    active_timers: HashMap<TimerId, Option<NodeId>>,
    next_timer_id: u64,
    internal_queue: VecDeque<EngineEvent>,
    active_invokes: HashMap<NodeId, Vec<InvokeToken>>,
    spawned_children: HashMap<ChildId, InvokeToken>,
    next_invoke_token: u64,
}

impl Engine {
    pub fn new(graph: Arc<IrGraph>, clock: Arc<dyn EngineClock>) -> Self {
        Self::with_config(graph, clock, EngineConfig::default())
    }

    pub fn with_config(
        graph: Arc<IrGraph>,
        clock: Arc<dyn EngineClock>,
        config: EngineConfig,
    ) -> Self {
        let context = graph.root_context.clone();
        Self {
            graph,
            clock,
            config,
            lifecycle: EngineLifecycle::Unstarted,
            context,
            active: HashSet::new(),
            shallow_history: HashMap::new(),
            deep_history: HashMap::new(),
            emitted: Vec::new(),
            logs: Vec::new(),
            pending_timers: Vec::new(),
            active_timers: HashMap::new(),
            next_timer_id: 1,
            internal_queue: VecDeque::new(),
            active_invokes: HashMap::new(),
            spawned_children: HashMap::new(),
            next_invoke_token: 1,
        }
    }

    pub fn graph(&self) -> &Arc<IrGraph> {
        &self.graph
    }

    pub fn clock(&self) -> &Arc<dyn EngineClock> {
        &self.clock
    }

    pub fn config(&self) -> EngineConfig {
        self.config
    }

    pub fn lifecycle(&self) -> &EngineLifecycle {
        &self.lifecycle
    }

    pub fn status(&self) -> MachineStatus {
        self.lifecycle.status()
    }

    pub fn context(&self) -> &Value {
        &self.context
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

    pub fn active_leaf_nodes(&self) -> Vec<NodeId> {
        let mut leaves: Vec<NodeId> = self
            .active
            .iter()
            .copied()
            .filter(|id| {
                let node = self.graph.node(*id);
                if node.is_compound || node.is_parallel {
                    !node.children.iter().any(|c| self.active.contains(c))
                } else {
                    !node.is_history
                }
            })
            .collect();
        leaves.sort_unstable();
        leaves
    }

    pub fn active_leaf_full_ids(&self) -> Vec<String> {
        self.active_leaf_nodes()
            .into_iter()
            .map(|id| self.graph.node(id).dotted_full.clone())
            .collect()
    }

    pub fn active_leaf_rel_ids(&self) -> Vec<String> {
        self.active_leaf_nodes()
            .into_iter()
            .map(|id| self.graph.node(id).dotted_rel.clone())
            .collect()
    }

    pub fn active_configuration(&self) -> Vec<NodeId> {
        let mut nodes: Vec<NodeId> = self.active.iter().copied().collect();
        nodes.sort_unstable();
        nodes
    }

    pub fn active_tags(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for id in self.active_configuration() {
            for tag in &self.graph.node(id).tags {
                if seen.insert(tag.as_str()) {
                    out.push(tag.clone());
                }
            }
        }
        out
    }

    pub fn matches_state_id(&self, state_id: &StateId) -> bool {
        self.active.iter().any(|id| {
            let n = self.graph.node(*id);
            &n.key == state_id || n.dotted_rel == state_id.as_str() || n.dotted_full == state_id.as_str()
        })
    }

    pub fn take_emitted(&mut self) -> Vec<EmittedEvent> {
        std::mem::take(&mut self.emitted)
    }

    pub fn take_logs(&mut self) -> Vec<LogEntry> {
        std::mem::take(&mut self.logs)
    }

    pub fn view(&self, in_flight_invokes: usize) -> ActorView {
        ActorView {
            state_ids: self.active_leaf_full_ids(),
            lifecycle: self.lifecycle.clone(),
            in_flight_invokes,
        }
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        let mut history = HashMap::new();
        for (&compound_id, saved) in &self.shallow_history {
            if let Some(first) = saved.first() {
                history.insert(
                    self.graph.node(compound_id).dotted_rel.clone(),
                    self.graph.node(*first).key.as_str().to_owned(),
                );
            }
        }
        let mut deep_history = HashMap::new();
        for (&parent_id, saved) in &self.deep_history {
            if !saved.is_empty() {
                let mut rels: Vec<String> = saved
                    .iter()
                    .map(|id| self.graph.node(*id).dotted_rel.clone())
                    .collect();
                rels.sort();
                deep_history.insert(
                    self.graph.node(parent_id).dotted_rel.clone(),
                    rels,
                );
            }
        }
        let now_ms = self.clock.now_ms();
        let mut pending_timers = Vec::new();
        let mut pending_raises = Vec::new();
        for timer in &self.pending_timers {
            let deadline = match timer.wall_due_epoch_ms {
                Some(due_at_epoch_ms) => TimerDeadline::WallEpochMs { due_at_epoch_ms },
                None => TimerDeadline::RelativeMs {
                    remaining_ms: (timer.due_ms - now_ms).max(0.0),
                },
            };
            match &timer.kind {
                TimerKind::After {
                    owner, after_index, ..
                } => {
                    pending_timers.push(PersistedTimer {
                        owner_state: self.graph.node(*owner).dotted_rel.clone(),
                        after_index: *after_index,
                        deadline,
                    });
                }
                TimerKind::Raise { event, payload } => {
                    pending_raises.push(PersistedRaise {
                        send_id: timer.send_id.clone(),
                        event: event.clone(),
                        payload: payload.clone(),
                        deadline,
                    });
                }
            }
        }
        EngineSnapshot {
            active_states: self.active_leaf_rel_ids(),
            history,
            deep_history,
            context: self.context.clone(),
            lifecycle: self.lifecycle.clone(),
            pending_timers,
            pending_raises,
        }
    }

    pub fn next_timer_due_ms(&self) -> Option<f64> {
        self.pending_timers
            .iter()
            .map(|t| t.due_ms)
            .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
    }

    pub fn active_invoke_count(&self) -> usize {
        self.active_invokes.values().map(Vec::len).sum()
    }

    pub fn abort(&mut self, reason: String) -> StepEffects {
        self.lifecycle = EngineLifecycle::Stopped {
            reason: StopReason::Aborted { reason },
        };
        self.drain_cancellation_effects()
    }

    pub fn fail(&mut self, message: String) -> StepEffects {
        self.lifecycle = EngineLifecycle::Failed { error: message };
        self.drain_cancellation_effects()
    }

    pub fn stop(&mut self) -> StepEffects {
        if matches!(
            self.lifecycle,
            EngineLifecycle::Unstarted | EngineLifecycle::Running
        ) {
            self.lifecycle = EngineLifecycle::Stopped {
                reason: StopReason::Cancelled,
            };
        }
        self.drain_cancellation_effects()
    }

    fn drain_cancellation_effects(&mut self) -> StepEffects {
        self.pending_timers.clear();
        self.active_timers.clear();
        self.internal_queue.clear();
        let mut cancel_invokes = Vec::new();
        for (_, tokens) in self.active_invokes.drain() {
            cancel_invokes.extend(tokens);
        }
        let stop_children: Vec<ChildId> = self.spawned_children.drain().map(|(id, _)| id).collect();
        StepEffects {
            start_invokes: Vec::new(),
            cancel_invokes,
            spawn_children: Vec::new(),
            stop_children,
        }
    }

    /// Starts the engine by entering the initial configuration and settling `always` / `on_done` / raised events.
    pub fn start(&mut self, host: &dyn EngineHost) -> Result<(StepReport, StepEffects), ChartRuntimeError> {
        if !matches!(self.lifecycle, EngineLifecycle::Unstarted) {
            return Ok((
                StepReport {
                    actions: Vec::new(),
                    changed: false,
                    unhandled: false,
                },
                StepEffects::default(),
            ));
        }
        self.lifecycle = EngineLifecycle::Running;
        let Some(initial) = self.graph.root_initial_node() else {
            return Err(ChartRuntimeError::EngineCompile(format!(
                "machine `{}` missing initial state `{}`",
                self.graph.machine_id, self.graph.root_initial
            )));
        };
        let init_event = EngineEvent::init();
        let mut actions = Vec::new();
        let mut effects = StepEffects::default();
        let mut enter_set = HashSet::new();
        self.add_descendants_to_enter(initial, &mut enter_set);
        let mut enter_order: Vec<NodeId> = enter_set.into_iter().collect();
        enter_order.sort_by_key(|id| (self.graph.node(*id).depth, *id));
        self.enter_states(
            &enter_order,
            &init_event,
            host,
            &mut actions,
            &mut effects,
        )?;
        self.settle_microsteps(host, &mut actions, &mut effects)?;
        Ok((
            StepReport {
                actions,
                changed: true,
                unhandled: false,
            },
            effects,
        ))
    }

    /// Rehydrates engine state from a persisted [`EngineSnapshot`] without mutating `IrGraph`
    /// or re-running `entry` actions of already-active states.
    /// Normalizes partial/conflicting/unknown configurations, stabilizes `always`/`on_done`
    /// microsteps, schedules `after` timers, and queues `invoke` specs for remaining active states.
    pub fn rehydrate(
        &mut self,
        snapshot: &EngineSnapshot,
        host: &dyn EngineHost,
    ) -> Result<(StepReport, StepEffects), ChartRuntimeError> {
        self.lifecycle = EngineLifecycle::Running;
        let ctx_compatible = !snapshot.context.is_null()
            && (!self.graph.root_context.is_object() || snapshot.context.is_object());
        if ctx_compatible {
            self.context = snapshot.context.clone();
        } else {
            self.context = self.graph.root_context.clone();
        }
        self.active.clear();
        self.shallow_history.clear();
        self.deep_history.clear();
        self.pending_timers.clear();
        self.active_timers.clear();
        self.internal_queue.clear();
        self.active_invokes.clear();
        self.spawned_children.clear();

        // Restore shallow history strictly within the parent node's subtree.
        for (compound_id, saved_child) in &snapshot.history {
            let Some(parent_node) = self
                .graph
                .resolve_rel_path(compound_id)
                .or_else(|| self.graph.resolve_state_id(&StateId::new(compound_id)))
            else {
                continue;
            };
            let parent_ir = self.graph.node(parent_node);
            if !parent_ir.is_compound && !parent_ir.is_parallel {
                continue;
            }
            let child_node = parent_ir
                .children
                .iter()
                .copied()
                .find(|cid| self.graph.node(*cid).key.as_str() == saved_child)
                .or_else(|| {
                    let nested = format!("{}.{saved_child}", parent_ir.dotted_rel);
                    self.graph
                        .resolve_rel_path(&nested)
                        .filter(|&cid| self.graph.is_descendant(cid, parent_node))
                })
                .or_else(|| {
                    self.graph
                        .resolve_state_id(&StateId::new(saved_child))
                        .filter(|&cid| self.graph.is_descendant(cid, parent_node))
                });
            if let Some(cid) = child_node
                && !self.graph.node(cid).is_history
            {
                let immediate = if self.graph.node(cid).parent == Some(parent_node) {
                    cid
                } else {
                    let mut cur = cid;
                    while let Some(p) = self.graph.node(cur).parent {
                        if p == parent_node {
                            break;
                        }
                        cur = p;
                    }
                    cur
                };
                self.shallow_history.insert(parent_node, vec![immediate]);
                self.deep_history.entry(parent_node).or_insert_with(|| vec![cid]);
            }
        }

        // Restore deep history strictly within each parent node's subtree.
        for (parent_key, saved_nodes) in &snapshot.deep_history {
            let Some(parent_node) = self
                .graph
                .resolve_rel_path(parent_key)
                .or_else(|| self.graph.resolve_state_id(&StateId::new(parent_key)))
            else {
                continue;
            };
            let parent_ir = self.graph.node(parent_node);
            if !parent_ir.is_compound && !parent_ir.is_parallel {
                continue;
            }
            let mut valid = Vec::new();
            for raw in saved_nodes {
                let rel = starness_ir::StatePath::parse(raw)
                    .strip_machine_prefix(&self.graph.machine_id)
                    .as_dotted();
                let resolved = self
                    .graph
                    .resolve_rel_path(&rel)
                    .filter(|&cid| self.graph.is_descendant(cid, parent_node))
                    .or_else(|| {
                        let nested = format!("{}.{rel}", parent_ir.dotted_rel);
                        self.graph
                            .resolve_rel_path(&nested)
                            .filter(|&cid| self.graph.is_descendant(cid, parent_node))
                    });
                if let Some(cid) = resolved
                    && !self.graph.node(cid).is_history
                    && !valid.contains(&cid)
                {
                    valid.push(cid);
                }
            }
            if !valid.is_empty() {
                valid.sort_unstable();
                self.deep_history.insert(parent_node, valid);
            }
        }

        // Pass 1: resolve raw paths, expand history pseudo-states, sort deepest-first,
        // and reject sibling conflicts inside any Compound (or root).
        let mut candidates = Vec::new();
        for raw_path in &snapshot.active_states {
            if raw_path.trim().is_empty() {
                continue;
            }
            let rel = starness_ir::StatePath::parse(raw_path)
                .strip_machine_prefix(&self.graph.machine_id)
                .as_dotted();
            let resolved = self
                .graph
                .resolve_rel_path(&rel)
                .or_else(|| self.graph.resolve_state_id(&StateId::new(rel.as_str())));
            if let Some(nid) = resolved {
                if self.graph.node(nid).is_history {
                    let mut expanded = HashSet::new();
                    self.add_target_and_ancestors_to_enter(
                        nid,
                        self.graph.node(nid).parent,
                        &mut expanded,
                    );
                    for eid in expanded {
                        if !self.graph.node(eid).is_history {
                            candidates.push(eid);
                        }
                    }
                } else {
                    candidates.push(nid);
                }
            }
        }

        if candidates.is_empty() {
            self.lifecycle = EngineLifecycle::Unstarted;
            return self.start(host);
        }

        candidates.sort_by_key(|id| (std::cmp::Reverse(self.graph.node(*id).depth), *id));
        candidates.dedup();

        let mut restored_nodes = HashSet::new();
        for nid in candidates {
            if self.conflicts_with_configuration(nid, &restored_nodes) {
                continue;
            }
            restored_nodes.insert(nid);
            let mut cur = self.graph.node(nid).parent;
            while let Some(p) = cur {
                restored_nodes.insert(p);
                cur = self.graph.node(p).parent;
            }
        }

        if restored_nodes.is_empty() {
            self.lifecycle = EngineLifecycle::Unstarted;
            return self.start(host);
        }

        // Pass 2: complete every active Compound with its initial child and every active Parallel
        // with all missing orthogonal regions.
        loop {
            let snapshot_nodes: Vec<NodeId> = {
                let mut v: Vec<NodeId> = restored_nodes.iter().copied().collect();
                v.sort_by_key(|id| (self.graph.node(*id).depth, *id));
                v
            };
            let prev_len = restored_nodes.len();
            for nid in snapshot_nodes {
                let node = self.graph.node(nid);
                if node.is_compound {
                    if !node.children.iter().any(|c| restored_nodes.contains(c))
                        && let Some(init) = node.initial_child
                    {
                        self.add_descendants_to_enter(init, &mut restored_nodes);
                    }
                } else if node.is_parallel {
                    for &region in &node.children {
                        if !self.graph.node(region).is_history
                            && !self.subtree_intersects(region, &restored_nodes)
                        {
                            self.add_descendants_to_enter(region, &mut restored_nodes);
                        }
                    }
                }
            }
            if restored_nodes.len() == prev_len {
                break;
            }
        }

        let mut ordered: Vec<NodeId> = restored_nodes.into_iter().collect();
        ordered.sort_by_key(|id| (self.graph.node(*id).depth, *id));

        let init_event = EngineEvent::init();
        let mut actions = Vec::new();
        let mut effects = StepEffects::default();
        for &node_id in &ordered {
            self.active.insert(node_id);
            let node = self.graph.node(node_id);
            if node.is_final && node.parent.is_none() {
                let out = self.eval_node_final_output(node_id, host)?;
                let output = if !out.is_null() {
                    out
                } else if !snapshot.output().is_null() {
                    snapshot.output().clone()
                } else {
                    self.graph.root_output.clone().unwrap_or(Value::Null)
                };
                self.lifecycle = EngineLifecycle::Done { output };
            }
        }

        if self.lifecycle.is_running() {
            let prev_leaves = self.active_leaf_nodes();
            let wall_now_ms = self.clock.wall_epoch_ms();
            let now_ms = self.clock.now_ms();

            // Restore persisted delayed raises BEFORE settling microsteps so `Cancel { send_id }`
            // during `always` / `on_done` chains can cancel them!
            for pr in &snapshot.pending_raises {
                let rem = pr.deadline.remaining_ms(wall_now_ms);
                let wall_due_epoch_ms = match pr.deadline {
                    TimerDeadline::WallEpochMs { due_at_epoch_ms } => Some(due_at_epoch_ms),
                    TimerDeadline::RelativeMs { .. } => {
                        wall_now_ms.map(|w| w.saturating_add(rem.round() as i64))
                    }
                };
                let timer_id = self.alloc_timer_id(None);
                self.pending_timers.push(PendingTimer {
                    id: timer_id,
                    due_ms: now_ms + rem,
                    wall_due_epoch_ms,
                    owner_node: None,
                    send_id: pr.send_id.clone(),
                    kind: TimerKind::Raise {
                        event: pr.event.clone(),
                        payload: pr.payload.clone(),
                    },
                });
            }

            // Build lookup of persisted `after` timer deadlines for restored active states.
            let mut persisted_after: HashMap<(NodeId, usize), (f64, Option<i64>)> = HashMap::new();
            for pt in &snapshot.pending_timers {
                let rel = starness_ir::StatePath::parse(&pt.owner_state)
                    .strip_machine_prefix(&self.graph.machine_id)
                    .as_dotted();
                if let Some(nid) = self
                    .graph
                    .resolve_rel_path(&rel)
                    .or_else(|| self.graph.resolve_state_id(&StateId::new(&rel)))
                {
                    let rem = pt.deadline.remaining_ms(wall_now_ms);
                    let wall_due = match pt.deadline {
                        TimerDeadline::WallEpochMs { due_at_epoch_ms } => Some(due_at_epoch_ms),
                        TimerDeadline::RelativeMs { .. } => {
                            wall_now_ms.map(|w| w.saturating_add(rem.round() as i64))
                        }
                    };
                    persisted_after.insert((nid, pt.after_index), (rem, wall_due));
                }
            }

            let mut queued_done = HashSet::new();
            for &node_id in &ordered {
                let node = self.graph.node(node_id);
                if node.is_final && node.parent.is_some() {
                    self.enqueue_done_events_for_final(node_id, host, Some(&mut queued_done))?;
                }
            }
            self.settle_microsteps(host, &mut actions, &mut effects)?;
            if self.lifecycle.is_running() {
                for node_id in ordered {
                    if !self.active.contains(&node_id) {
                        continue;
                    }
                    if !self
                        .pending_timers
                        .iter()
                        .any(|t| t.owner_node == Some(node_id))
                    {
                        self.schedule_node_after_timers_with_overrides(
                            node_id,
                            &init_event,
                            host,
                            &persisted_after,
                        )?;
                    }
                    if !self.active_invokes.contains_key(&node_id) {
                        self.queue_node_invokes(node_id, &mut effects);
                    }
                }
            }
            let changed = self.active_leaf_nodes() != prev_leaves;
            return Ok((
                StepReport {
                    actions,
                    changed,
                    unhandled: false,
                },
                effects,
            ));
        }

        Ok((
            StepReport {
                actions,
                changed: false,
                unhandled: false,
            },
            effects,
        ))
    }

    fn conflicts_with_configuration(&self, candidate: NodeId, existing: &HashSet<NodeId>) -> bool {
        let mut child_on_path = candidate;
        let mut cur = self.graph.node(candidate).parent;
        while let Some(parent_id) = cur {
            let parent = self.graph.node(parent_id);
            if parent.is_compound
                && parent
                    .children
                    .iter()
                    .any(|&c| c != child_on_path && existing.contains(&c))
            {
                return true;
            }
            child_on_path = parent_id;
            cur = parent.parent;
        }
        cur.is_none()
            && self
                .graph
                .root_children
                .iter()
                .any(|&c| c != child_on_path && existing.contains(&c))
    }

    /// Processes a single event through one complete macrostep (including `always`, `on_done`, and raised internal events).
    pub fn step(
        &mut self,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<(StepReport, StepEffects), ChartRuntimeError> {
        if !self.lifecycle.is_running() {
            return Ok((
                StepReport {
                    actions: Vec::new(),
                    changed: false,
                    unhandled: true,
                },
                StepEffects::default(),
            ));
        }

        let prev_leaves = self.active_leaf_nodes();
        let prev_ctx = self.context.clone();
        let mut actions = Vec::new();
        let mut effects = StepEffects::default();

        let matched = self.handle_single_event(event, host, &mut actions, &mut effects)?;
        if matched && self.lifecycle.is_running() {
            self.settle_microsteps(host, &mut actions, &mut effects)?;
        }

        let changed = self.active_leaf_nodes() != prev_leaves || self.context != prev_ctx;
        Ok((
            StepReport {
                actions,
                changed,
                unhandled: !matched,
            },
            effects,
        ))
    }

    /// Pops and returns the earliest timer whose `due_ms <= now_ms`.
    pub fn pop_due_timer(&mut self, now_ms: f64) -> Option<EngineEvent> {
        self.pop_due_timer_at(now_ms, None)
    }

    /// Pops and returns the earliest timer due under either monotonic `now_ms` or wall-clock
    /// `wall_now_ms` (`wall_due_epoch_ms <= wall_now_ms`).
    pub fn pop_due_timer_at(
        &mut self,
        now_ms: f64,
        wall_now_ms: Option<i64>,
    ) -> Option<EngineEvent> {
        if !self.lifecycle.is_running() {
            return None;
        }
        let mut best_idx: Option<usize> = None;
        for (idx, timer) in self.pending_timers.iter().enumerate() {
            let due_monotonic = timer.due_ms <= now_ms;
            let due_wall = timer
                .wall_due_epoch_ms
                .zip(wall_now_ms)
                .is_some_and(|(due, wnow)| due <= wnow);
            if due_monotonic || due_wall {
                let is_earlier = match best_idx {
                    None => true,
                    Some(prev) => timer.due_ms < self.pending_timers[prev].due_ms,
                };
                if is_earlier {
                    best_idx = Some(idx);
                }
            }
        }
        let timer = self.pending_timers.remove(best_idx?);
        let ev = match timer.kind {
            TimerKind::After {
                owner,
                after_index,
                state_id,
                delay_ms,
            } => EngineEvent::after(owner, after_index, timer.id, &state_id, delay_ms),
            TimerKind::Raise { event, payload } => {
                EngineEvent::delayed_raise(timer.id, event, payload)
            }
        };
        Some(ev)
    }

    /// Releases tracking for a finished/errored invoke token and returns whether it was still active.
    pub fn complete_invoke_token(&mut self, owner: NodeId, token: InvokeToken) -> bool {
        let Some(tokens) = self.active_invokes.get_mut(&owner) else {
            return false;
        };
        let Some(pos) = tokens.iter().position(|t| *t == token) else {
            return false;
        };
        tokens.remove(pos);
        if tokens.is_empty() {
            self.active_invokes.remove(&owner);
        }
        true
    }

    /// Releases tracking for a finished/errored dynamically spawned child and returns whether it was still active.
    pub fn complete_spawned_child(&mut self, id: &ChildId, token: InvokeToken) -> bool {
        if self.spawned_children.get(id) == Some(&token) {
            self.spawned_children.remove(id);
            true
        } else {
            false
        }
    }

    fn settle_microsteps(
        &mut self,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
        effects: &mut StepEffects,
    ) -> Result<(), ChartRuntimeError> {
        let mut steps = 0usize;
        let max_microsteps = self.config.max_microsteps;
        loop {
            if !self.lifecycle.is_running() {
                break;
            }
            if steps >= max_microsteps {
                let msg = format!(
                    "exceeded max microsteps ({max_microsteps}) evaluating always/internal/on_done transitions"
                );
                let cancel = self.fail(msg.clone());
                effects.cancel_invokes.extend(cancel.cancel_invokes);
                effects.stop_children.extend(cancel.stop_children);
                return Err(ChartRuntimeError::Execution(msg));
            }
            steps += 1;

            let always_ev = EngineEvent::always();
            let always_selected = self.select_always_transitions(&always_ev, host)?;
            if !always_selected.is_empty() {
                self.execute_transitions(&always_selected, &always_ev, host, actions, effects)?;
                continue;
            }

            if let Some(internal_ev) = self.internal_queue.pop_front() {
                let _ = self.handle_single_event(&internal_ev, host, actions, effects)?;
                continue;
            }

            break;
        }
        Ok(())
    }

    fn handle_single_event(
        &mut self,
        event: &EngineEvent,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
        effects: &mut StepEffects,
    ) -> Result<bool, ChartRuntimeError> {
        let selected = match event {
            EngineEvent::DoneActor {
                owner,
                ordinal,
                token,
                ..
            } => {
                if let Some(tok) = *token
                    && !self.complete_invoke_token(*owner, tok)
                {
                    return Ok(false);
                }
                if !self.active.contains(owner) {
                    return Ok(false);
                }
                let outcomes = self
                    .graph
                    .node(*owner)
                    .invoke
                    .get(*ordinal)
                    .map(|i| i.on_done.clone())
                    .unwrap_or_default();
                match self.pick_outcome(*owner, &outcomes, event, host)? {
                    Some(outcome) => vec![SelectedTransition {
                        source: *owner,
                        targets: self.resolve_targets(*owner, outcome.all_targets()),
                        reenter: outcome.reenter,
                        assign: outcome.assign.clone(),
                        actions: outcome.actions.clone(),
                    }],
                    None => return Ok(true),
                }
            }
            EngineEvent::ErrorActor {
                owner,
                ordinal,
                token,
                error,
                ..
            } => {
                if let Some(tok) = *token
                    && !self.complete_invoke_token(*owner, tok)
                {
                    return Ok(false);
                }
                if !self.active.contains(owner) {
                    return Ok(false);
                }
                let outcomes = self
                    .graph
                    .node(*owner)
                    .invoke
                    .get(*ordinal)
                    .map(|i| i.on_error.clone())
                    .unwrap_or_default();
                match self.pick_outcome(*owner, &outcomes, event, host)? {
                    Some(outcome) => vec![SelectedTransition {
                        source: *owner,
                        targets: self.resolve_targets(*owner, outcome.all_targets()),
                        reenter: outcome.reenter,
                        assign: outcome.assign.clone(),
                        actions: outcome.actions.clone(),
                    }],
                    None => {
                        let msg = if error.is_empty() {
                            "invoke failed".to_owned()
                        } else {
                            error.clone()
                        };
                        let cancel = self.fail(msg);
                        effects.cancel_invokes.extend(cancel.cancel_invokes);
                        effects.stop_children.extend(cancel.stop_children);
                        return Ok(true);
                    }
                }
            }
            EngineEvent::After {
                owner,
                after_index,
                timer_id,
                ..
            } => {
                if self.active_timers.remove(timer_id).is_none() {
                    return Ok(false);
                }
                if !self.active.contains(owner) {
                    return Ok(false);
                }
                let outcomes = self
                    .graph
                    .node(*owner)
                    .after
                    .get(*after_index)
                    .map(|a| a.outcomes.clone())
                    .unwrap_or_default();
                match self.pick_outcome(*owner, &outcomes, event, host)? {
                    Some(outcome) => vec![SelectedTransition {
                        source: *owner,
                        targets: self.resolve_targets(*owner, outcome.all_targets()),
                        reenter: outcome.reenter,
                        assign: outcome.assign.clone(),
                        actions: outcome.actions.clone(),
                    }],
                    None => return Ok(false),
                }
            }
            EngineEvent::DoneState { owner, .. } => {
                let mut found = Vec::new();
                for node_id in self.active_configuration() {
                    if node_id == *owner {
                        let node = self.graph.node(node_id);
                        if !node.on_done.is_empty()
                            && self.is_node_done(node_id)
                            && let Some(outcome) =
                                self.pick_outcome(node_id, &node.on_done, event, host)?
                        {
                            found.push(SelectedTransition {
                                source: node_id,
                                targets: self.resolve_targets(node_id, outcome.all_targets()),
                                reenter: outcome.reenter,
                                assign: outcome.assign.clone(),
                                actions: outcome.actions.clone(),
                            });
                        }
                    }
                }
                found
            }
            EngineEvent::Always => self.select_always_transitions(event, host)?,
            EngineEvent::DelayedRaise { timer_id, .. } => {
                if self.active_timers.remove(timer_id).is_none() {
                    return Ok(false);
                }
                let (selected, forbidden) = self.select_event_transitions(event, host)?;
                if selected.is_empty() {
                    return Ok(forbidden);
                }
                selected
            }
            EngineEvent::External { .. } | EngineEvent::Internal { .. } | EngineEvent::Init => {
                let (selected, forbidden) = self.select_event_transitions(event, host)?;
                if selected.is_empty() {
                    return Ok(forbidden);
                }
                selected
            }
        };

        if selected.is_empty() {
            return Ok(false);
        }

        self.execute_transitions(&selected, event, host, actions, effects)?;
        Ok(true)
    }

    fn resolve_targets(&self, scope: NodeId, raw: &[StateId]) -> Vec<NodeId> {
        raw.iter()
            .filter_map(|t| self.graph.resolve_target(scope, t))
            .collect()
    }

    fn select_event_transitions(
        &self,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<(Vec<SelectedTransition>, bool), ChartRuntimeError> {
        let mut selected: Vec<SelectedTransition> = Vec::new();
        let mut blocked_ancestors: HashSet<NodeId> = HashSet::new();
        let mut forbidden = false;
        let leaves = self.active_leaf_nodes();

        for leaf in leaves {
            let mut cursor = Some(leaf);
            while let Some(node_id) = cursor {
                if blocked_ancestors.contains(&node_id) {
                    break;
                }
                let node = self.graph.node(node_id);
                let mut matching: Vec<((u8, usize), usize)> = node
                    .on
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, tr)| {
                        event_match_specificity(&tr.event, event.event_type()).map(|spec| (spec, idx))
                    })
                    .collect();
                // Exact > longest prefix > "*", preserving declaration order on ties.
                matching.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

                let mut handled_here = false;
                for (_, tr_idx) in matching {
                    let tr = &node.on[tr_idx];
                    match &tr.kind {
                        TransitionKind::Forbid => {
                            forbidden = true;
                            blocked_ancestors.insert(node_id);
                            let mut anc = node.parent;
                            while let Some(a) = anc {
                                blocked_ancestors.insert(a);
                                anc = self.graph.node(a).parent;
                            }
                            handled_here = true;
                            break;
                        }
                        TransitionKind::Transition {
                            guard,
                            actions,
                            assign,
                            reenter,
                            ..
                        } => {
                            let ok = match guard {
                                Some(g) => self.eval_guard(node_id, g, event, host)?,
                                None => true,
                            };
                            if ok {
                                let resolved = self.resolve_targets(node_id, tr.all_targets());
                                // Avoid duplicating an ancestor transition already selected via a sibling leaf.
                                let duplicate = selected.iter().any(|existing| {
                                    existing.source == node_id
                                        && existing.targets == resolved
                                        && existing.reenter == *reenter
                                });
                                if !duplicate {
                                    selected.push(SelectedTransition {
                                        source: node_id,
                                        targets: resolved,
                                        reenter: *reenter,
                                        assign: assign.clone(),
                                        actions: actions.clone(),
                                    });
                                }
                                handled_here = true;
                                break;
                            }
                        }
                    }
                }
                if handled_here {
                    break;
                }
                cursor = node.parent;
            }
        }

        if !blocked_ancestors.is_empty() {
            selected.retain(|s| !blocked_ancestors.contains(&s.source));
        }

        Ok((self.resolve_conflicts(selected), forbidden))
    }

    fn select_always_transitions(
        &self,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<Vec<SelectedTransition>, ChartRuntimeError> {
        let mut selected: Vec<SelectedTransition> = Vec::new();
        for leaf in self.active_leaf_nodes() {
            let mut cursor = Some(leaf);
            while let Some(node_id) = cursor {
                let node = self.graph.node(node_id);
                if !node.always.is_empty()
                    && let Some(outcome) = self.pick_outcome(node_id, &node.always, event, host)?
                {
                    let resolved = self.resolve_targets(node_id, outcome.all_targets());
                    let duplicate = selected.iter().any(|existing| {
                        existing.source == node_id
                            && existing.targets == resolved
                            && existing.reenter == outcome.reenter
                    });
                    if !duplicate {
                        selected.push(SelectedTransition {
                            source: node_id,
                            targets: resolved,
                            reenter: outcome.reenter,
                            assign: outcome.assign.clone(),
                            actions: outcome.actions.clone(),
                        });
                    }
                    break;
                }
                cursor = node.parent;
            }
        }
        Ok(self.resolve_conflicts(selected))
    }

    fn resolve_conflicts(&self, candidates: Vec<SelectedTransition>) -> Vec<SelectedTransition> {
        if candidates.len() <= 1 {
            return candidates;
        }
        let mut filtered: Vec<(SelectedTransition, HashSet<NodeId>)> = Vec::new();
        for cand in candidates {
            let cand_exit = self.compute_exit_set(&cand);
            let mut preempted_indices = Vec::new();
            let mut rejected = false;
            for (idx, (prev, prev_exit)) in filtered.iter().enumerate() {
                let intersects = if !cand_exit.is_empty() && !prev_exit.is_empty() {
                    cand_exit.iter().any(|n| prev_exit.contains(n))
                } else if cand_exit.is_empty() && !prev_exit.is_empty() {
                    prev_exit.contains(&cand.source)
                } else if !cand_exit.is_empty() && prev_exit.is_empty() {
                    cand_exit.contains(&prev.source)
                } else {
                    cand.source == prev.source
                };
                if !intersects {
                    continue;
                }
                // W3C SCXML: descendant source preempts ancestor source; otherwise document order wins.
                if self.graph.is_descendant(cand.source, prev.source) {
                    preempted_indices.push(idx);
                } else {
                    rejected = true;
                    break;
                }
            }
            if !rejected {
                for idx in preempted_indices.into_iter().rev() {
                    filtered.remove(idx);
                }
                filtered.push((cand, cand_exit));
            }
        }
        filtered.into_iter().map(|(tr, _)| tr).collect()
    }

    fn enqueue_done_events_for_final(
        &mut self,
        final_node_id: NodeId,
        host: &dyn EngineHost,
        mut dedup: Option<&mut HashSet<NodeId>>,
    ) -> Result<(), ChartRuntimeError> {
        let Some(parent_id) = self.graph.node(final_node_id).parent else {
            return Ok(());
        };
        let parent = self.graph.node(parent_id);
        let done_output = self.eval_node_final_output(final_node_id, host)?;

        let parent_done = if parent.is_compound {
            true
        } else if parent.is_parallel {
            self.is_node_done(parent_id)
        } else {
            false
        };
        if !parent_done {
            return Ok(());
        }

        let should_queue_parent = dedup
            .as_deref_mut()
            .is_none_or(|seen| seen.insert(parent_id));
        if should_queue_parent {
            self.internal_queue.push_back(EngineEvent::done_state_with_output(
                parent_id,
                parent.key.as_str(),
                done_output,
            ));
        }

        let mut anc = parent.parent;
        while let Some(anc_id) = anc {
            let anc_node = self.graph.node(anc_id);
            if anc_node.is_parallel && self.is_node_done(anc_id) {
                let should_queue_anc = dedup
                    .as_deref_mut()
                    .is_none_or(|seen| seen.insert(anc_id));
                if should_queue_anc {
                    self.internal_queue.push_back(EngineEvent::done_state_with_output(
                        anc_id,
                        anc_node.key.as_str(),
                        Value::Null,
                    ));
                }
                anc = anc_node.parent;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn is_node_done(&self, node_id: NodeId) -> bool {
        let node = self.graph.node(node_id);
        if node.is_compound {
            node.children
                .iter()
                .any(|cid| self.active.contains(cid) && self.graph.node(*cid).is_final)
        } else if node.is_parallel {
            let mut has_region = false;
            for &region in &node.children {
                if self.graph.node(region).is_history {
                    continue;
                }
                has_region = true;
                if !self.active.contains(&region) || !self.is_node_done(region) {
                    return false;
                }
            }
            has_region
        } else {
            node.is_final
        }
    }

    fn pick_outcome<'a>(
        &self,
        scope: NodeId,
        outcomes: &'a [OutcomeDef],
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<Option<&'a OutcomeDef>, ChartRuntimeError> {
        for outcome in outcomes {
            let ok = match &outcome.guard {
                Some(g) => self.eval_guard(scope, g, event, host)?,
                None => true,
            };
            if ok {
                return Ok(Some(outcome));
            }
        }
        Ok(None)
    }

    fn eval_guard(
        &self,
        scope: NodeId,
        guard: &GuardRef,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<bool, ChartRuntimeError> {
        match guard {
            GuardRef::Named(name) => host.eval_guard_named(name, &self.context, event),
            GuardRef::StarlarkSlot(slot) => host.eval_guard_slot(*slot, &self.context, event),
            GuardRef::StateIn(state_id) => {
                if let Some(resolved) = self.graph.resolve_target(scope, state_id) {
                    Ok(self.active.contains(&resolved))
                } else {
                    Ok(self.matches_state_id(state_id))
                }
            }
            GuardRef::ChildFinalState(state_id) => {
                match event {
                    EngineEvent::DoneActor { output, .. } => {
                        Ok(output.get("final_state").and_then(Value::as_str)
                            == Some(state_id.as_str()))
                    }
                    other => {
                        let payload = other.payload();
                        let actual = payload
                            .get("output")
                            .and_then(|o| o.get("final_state"))
                            .or_else(|| payload.get("final_state"))
                            .and_then(Value::as_str);
                        Ok(actual == Some(state_id.as_str()))
                    }
                }
            }
            GuardRef::AllOf(items) => {
                for item in items {
                    if !self.eval_guard(scope, item, event, host)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            GuardRef::AnyOf(items) => {
                for item in items {
                    if self.eval_guard(scope, item, event, host)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            GuardRef::Not(inner) => Ok(!self.eval_guard(scope, inner, event, host)?),
        }
    }

    fn compute_transition_domain(&self, tr: &SelectedTransition) -> Option<Option<NodeId>> {
        if tr.targets.is_empty() {
            return None;
        }
        let anchor = |target: NodeId| -> NodeId {
            let target_node = self.graph.node(target);
            if target_node.is_history {
                target_node.parent.unwrap_or(target)
            } else {
                target
            }
        };

        let src_node = self.graph.node(tr.source);
        if tr.targets.len() == 1 {
            let target = tr.targets[0];
            let target_anchor = anchor(target);
            if !tr.reenter && !src_node.is_history {
                if target == tr.source {
                    // Internal self-transition: keep source active (exits descendants if compound/parallel, nothing if atomic).
                    return Some(Some(tr.source));
                }
                if src_node.is_compound
                    && (target_anchor == tr.source
                        || self.graph.is_descendant(target_anchor, tr.source))
                {
                    // Internal transition from a Compound state to a descendant: domain is source.
                    return Some(Some(tr.source));
                }
            }
            return Some(self.graph.find_lcca(tr.source, target_anchor));
        }

        let mut all_nodes = Vec::with_capacity(tr.targets.len() + 1);
        all_nodes.push(tr.source);
        for &t in &tr.targets {
            all_nodes.push(anchor(t));
        }
        Some(self.graph.find_lcca_many(&all_nodes))
    }

    fn compute_exit_set(&self, tr: &SelectedTransition) -> HashSet<NodeId> {
        let mut exits = HashSet::new();
        let Some(domain) = self.compute_transition_domain(tr) else {
            return exits;
        };
        for &active_id in &self.active {
            let inside_domain = match domain {
                Some(d) => self.graph.is_descendant(active_id, d),
                None => true,
            };
            if inside_domain {
                exits.insert(active_id);
            }
        }
        exits
    }

    fn execute_transitions(
        &mut self,
        transitions: &[SelectedTransition],
        event: &EngineEvent,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
        effects: &mut StepEffects,
    ) -> Result<(), ChartRuntimeError> {
        let mut exit_set = HashSet::new();
        let mut enter_set = HashSet::new();

        for tr in transitions {
            if tr.targets.is_empty() {
                continue;
            }
            if tr.targets.len() == 1 && !tr.reenter && tr.targets[0] == tr.source {
                let src_node = self.graph.node(tr.source);
                if src_node.is_compound {
                    exit_set.extend(self.compute_exit_set(tr));
                    if let Some(init) = src_node.initial_child {
                        self.add_descendants_to_enter(init, &mut enter_set);
                    }
                } else if src_node.is_parallel {
                    exit_set.extend(self.compute_exit_set(tr));
                    for &region in &src_node.children {
                        if !self.graph.node(region).is_history {
                            self.add_descendants_to_enter(region, &mut enter_set);
                        }
                    }
                }
                continue;
            }
            exit_set.extend(self.compute_exit_set(tr));
            let domain = self.compute_transition_domain(tr).flatten();
            self.add_targets_and_ancestors_to_enter(&tr.targets, domain, &mut enter_set);
        }

        // 1. Exit states (deepest-first, reverse declaration order).
        let mut exit_order: Vec<NodeId> = exit_set.into_iter().collect();
        exit_order.sort_by_key(|id| (std::cmp::Reverse(self.graph.node(*id).depth), std::cmp::Reverse(*id)));
        for &node_id in &exit_order {
            self.record_history_on_exit(node_id);
        }
        for node_id in exit_order {
            self.exit_state(node_id, event, host, actions, effects)?;
        }

        // 2. Execute transition assign + actions.
        for tr in transitions {
            if let Some(assign) = &tr.assign {
                self.exec_assign(assign, event, host, actions)?;
            }
            let tr_actions = tr.actions.clone();
            self.exec_actions(&tr_actions, event, host, actions, effects)?;
        }

        // 3. Enter states (shallowest-first, declaration order).
        let mut enter_order: Vec<NodeId> = enter_set.into_iter().collect();
        enter_order.sort_by_key(|id| (self.graph.node(*id).depth, *id));
        self.enter_states(&enter_order, event, host, actions, effects)?;

        Ok(())
    }

    fn record_history_on_exit(&mut self, node_id: NodeId) {
        let node = self.graph.node(node_id);
        if !node.is_compound && !node.is_parallel {
            return;
        }
        let immediate: Vec<NodeId> = node
            .children
            .iter()
            .copied()
            .filter(|cid| self.active.contains(cid) && !self.graph.node(*cid).is_history)
            .collect();
        if !immediate.is_empty() {
            self.shallow_history.insert(node_id, immediate);
        }
        let mut deep: Vec<NodeId> = self
            .active
            .iter()
            .copied()
            .filter(|&aid| {
                self.graph.is_descendant(aid, node_id)
                    && !self.graph.node(aid).is_compound
                    && !self.graph.node(aid).is_parallel
                    && !self.graph.node(aid).is_history
            })
            .collect();
        deep.sort_unstable();
        if !deep.is_empty() {
            self.deep_history.insert(node_id, deep);
        }
    }

    fn exit_state(
        &mut self,
        node_id: NodeId,
        event: &EngineEvent,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
        effects: &mut StepEffects,
    ) -> Result<(), ChartRuntimeError> {
        let exit_actions = self.graph.node(node_id).exit.clone();
        self.exec_actions(&exit_actions, event, host, actions, effects)?;
        self.active.remove(&node_id);

        // Cancel `after` timers owned by this state (including any already popped but undelivered).
        self.pending_timers
            .retain(|t| t.owner_node != Some(node_id));
        self.active_timers
            .retain(|_, owner| *owner != Some(node_id));

        // Cancel any active invocations owned by this state.
        if let Some(tokens) = self.active_invokes.remove(&node_id) {
            for tok in tokens {
                if let Some(pos) = effects.start_invokes.iter().position(|s| s.token == tok) {
                    effects.start_invokes.remove(pos);
                } else {
                    effects.cancel_invokes.push(tok);
                }
            }
        }
        Ok(())
    }

    fn enter_states(
        &mut self,
        order: &[NodeId],
        event: &EngineEvent,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
        effects: &mut StepEffects,
    ) -> Result<(), ChartRuntimeError> {
        for &node_id in order {
            self.active.insert(node_id);
            let entry_actions = self.graph.node(node_id).entry.clone();
            self.exec_actions(&entry_actions, event, host, actions, effects)?;

            let node = self.graph.node(node_id);
            if node.is_final {
                if node.parent.is_none() {
                    let out = self.eval_node_final_output(node_id, host)?;
                    let output = if !out.is_null() {
                        out
                    } else {
                        self.graph.root_output.clone().unwrap_or(Value::Null)
                    };
                    self.lifecycle = EngineLifecycle::Done { output };
                } else {
                    self.enqueue_done_events_for_final(node_id, host, None)?;
                }
            }

            self.schedule_node_after_timers(node_id, event, host)?;
            self.queue_node_invokes(node_id, effects);
        }
        Ok(())
    }

    fn add_targets_and_ancestors_to_enter(
        &self,
        targets: &[NodeId],
        domain: Option<NodeId>,
        enter_set: &mut HashSet<NodeId>,
    ) {
        if targets.len() == 1 {
            self.add_target_and_ancestors_to_enter(targets[0], domain, enter_set);
            return;
        }
        // Pass 1: add every explicit target + its descendants + its ancestors up to `domain`,
        // deferring default parallel-region fill until all targets are recorded.
        let mut parallel_ancestors = Vec::new();
        for &target in targets {
            self.add_target_subtree_only(target, domain, enter_set, &mut parallel_ancestors);
        }
        // Pass 2: fill in any orthogonal parallel regions not explicitly targeted.
        for anc in parallel_ancestors {
            for &region in &self.graph.node(anc).children {
                if !self.graph.node(region).is_history && !self.subtree_intersects(region, enter_set)
                {
                    self.add_descendants_to_enter(region, enter_set);
                }
            }
        }
    }

    fn add_target_subtree_only(
        &self,
        target: NodeId,
        domain: Option<NodeId>,
        enter_set: &mut HashSet<NodeId>,
        parallel_ancestors: &mut Vec<NodeId>,
    ) {
        let target_node = self.graph.node(target);
        if target_node.is_history {
            if let Some(p) = target_node.parent {
                let saved = if target_node.history_deep {
                    self.deep_history.get(&p)
                } else {
                    self.shallow_history.get(&p)
                };
                if let Some(restored) = saved {
                    for &rid in restored {
                        self.add_descendants_to_enter(rid, enter_set);
                        let mut cur = self.graph.node(rid).parent;
                        while let Some(anc) = cur {
                            if Some(anc) == domain {
                                break;
                            }
                            enter_set.insert(anc);
                            if self.graph.node(anc).is_parallel && !parallel_ancestors.contains(&anc)
                            {
                                parallel_ancestors.push(anc);
                            }
                            cur = self.graph.node(anc).parent;
                        }
                    }
                    return;
                }
                if let Some(default_id) = &target_node.history_default_target
                    && let Some(default_node) = self.graph.resolve_target(p, default_id)
                {
                    self.add_target_subtree_only(default_node, domain, enter_set, parallel_ancestors);
                    return;
                }
                self.add_target_subtree_only(p, domain, enter_set, parallel_ancestors);
            }
            return;
        }

        self.add_descendants_to_enter(target, enter_set);
        let mut cur = self.graph.node(target).parent;
        while let Some(anc) = cur {
            if Some(anc) == domain {
                break;
            }
            enter_set.insert(anc);
            if self.graph.node(anc).is_parallel && !parallel_ancestors.contains(&anc) {
                parallel_ancestors.push(anc);
            }
            cur = self.graph.node(anc).parent;
        }
    }

    fn add_target_and_ancestors_to_enter(
        &self,
        target: NodeId,
        domain: Option<NodeId>,
        enter_set: &mut HashSet<NodeId>,
    ) {
        let target_node = self.graph.node(target);
        if target_node.is_history {
            let parent = target_node.parent;
            if let Some(p) = parent {
                let saved = if target_node.history_deep {
                    self.deep_history.get(&p)
                } else {
                    self.shallow_history.get(&p)
                };
                if let Some(restored) = saved {
                    let mut parallel_ancestors = Vec::new();
                    for &rid in restored {
                        self.add_descendants_to_enter(rid, enter_set);
                        let mut cur = self.graph.node(rid).parent;
                        while let Some(anc) = cur {
                            if Some(anc) == domain {
                                break;
                            }
                            enter_set.insert(anc);
                            if self.graph.node(anc).is_parallel
                                && !parallel_ancestors.contains(&anc)
                            {
                                parallel_ancestors.push(anc);
                            }
                            cur = self.graph.node(anc).parent;
                        }
                    }
                    for anc in parallel_ancestors {
                        for &region in &self.graph.node(anc).children {
                            if !self.graph.node(region).is_history
                                && !self.subtree_intersects(region, enter_set)
                            {
                                self.add_descendants_to_enter(region, enter_set);
                            }
                        }
                    }
                    return;
                }
                if let Some(default_id) = &target_node.history_default_target
                    && let Some(default_node) = self.graph.resolve_target(p, default_id)
                {
                    self.add_target_and_ancestors_to_enter(default_node, domain, enter_set);
                    return;
                }
                self.add_target_and_ancestors_to_enter(p, domain, enter_set);
            }
            return;
        }

        self.add_descendants_to_enter(target, enter_set);
        let mut cur = self.graph.node(target).parent;
        while let Some(anc) = cur {
            if Some(anc) == domain {
                break;
            }
            enter_set.insert(anc);
            if self.graph.node(anc).is_parallel {
                for &region in &self.graph.node(anc).children {
                    if !self.graph.node(region).is_history
                        && !self.subtree_intersects(region, enter_set)
                    {
                        self.add_descendants_to_enter(region, enter_set);
                    }
                }
            }
            cur = self.graph.node(anc).parent;
        }
    }

    fn add_descendants_to_enter(&self, node_id: NodeId, enter_set: &mut HashSet<NodeId>) {
        let node = self.graph.node(node_id);
        if node.is_history {
            self.add_target_and_ancestors_to_enter(node_id, node.parent, enter_set);
            return;
        }
        enter_set.insert(node_id);
        if node.is_compound {
            if !node.children.iter().any(|c| enter_set.contains(c))
                && let Some(init) = node.initial_child
            {
                self.add_descendants_to_enter(init, enter_set);
            }
        } else if node.is_parallel {
            for &region in &node.children {
                if !self.graph.node(region).is_history
                    && !self.subtree_intersects(region, enter_set)
                {
                    self.add_descendants_to_enter(region, enter_set);
                }
            }
        }
    }

    fn subtree_intersects(&self, root: NodeId, set: &HashSet<NodeId>) -> bool {
        if set.contains(&root) {
            return true;
        }
        self.graph
            .node(root)
            .children
            .iter()
            .any(|&c| self.subtree_intersects(c, set))
    }

    fn exec_assign(
        &mut self,
        assign: &AssignRef,
        event: &EngineEvent,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
    ) -> Result<(), ChartRuntimeError> {
        match assign {
            AssignRef::StarlarkSlot(slot) => {
                actions.push(AssignRef::starlark_slot_name(*slot));
                let next_ctx = host.eval_assign_slot(*slot, &self.context, event)?;
                self.context = next_ctx;
            }
        }
        Ok(())
    }

    fn exec_actions(
        &mut self,
        action_list: &[ActionDef],
        event: &EngineEvent,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
        effects: &mut StepEffects,
    ) -> Result<(), ChartRuntimeError> {
        for act in action_list {
            match act {
                ActionDef::Named(name) => {
                    actions.push(name.clone());
                    host.eval_action_named(name, &mut self.context, event)?;
                }
                ActionDef::Raise {
                    event: ev_name,
                    payload,
                    delay,
                    id,
                } => {
                    if let Some(delay_ref) = delay {
                        let ms = self.eval_delay(delay_ref, event, host)?;
                        let wall_due_epoch_ms = self
                            .clock
                            .wall_epoch_ms()
                            .map(|w| w.saturating_add(ms.round() as i64));
                        let timer_id = self.alloc_timer_id(None);
                        self.pending_timers.push(PendingTimer {
                            id: timer_id,
                            due_ms: self.clock.now_ms() + ms,
                            wall_due_epoch_ms,
                            owner_node: None,
                            send_id: id.clone(),
                            kind: TimerKind::Raise {
                                event: ev_name.clone(),
                                payload: payload.clone(),
                            },
                        });
                    } else {
                        self.internal_queue
                            .push_back(EngineEvent::internal(ev_name.clone(), payload.clone()));
                    }
                }
                ActionDef::Cancel { send_id } => {
                    let active_timers = &mut self.active_timers;
                    self.pending_timers.retain(|t| {
                        if t.send_id.as_deref() == Some(send_id.as_str()) {
                            active_timers.remove(&t.id);
                            false
                        } else {
                            true
                        }
                    });
                }
                ActionDef::Emit {
                    event: ev_name,
                    payload,
                } => {
                    let resolved = match payload {
                        EmitPayload::Static(val) => val.clone(),
                        EmitPayload::DynamicSlot(slot) => {
                            host.eval_emit_slot(*slot, &self.context, event)?
                        }
                    };
                    self.emitted.push(EmittedEvent {
                        event: ev_name.clone(),
                        payload: resolved.clone(),
                    });
                    host.on_emitted(ev_name, &resolved);
                }
                ActionDef::SendTo {
                    target,
                    event: ev_name,
                    payload,
                    delay,
                    id,
                } => {
                    if matches!(target, SendTarget::SelfActor) {
                        if let Some(delay_ref) = delay {
                            let ms = self.eval_delay(delay_ref, event, host)?;
                            let wall_due_epoch_ms = self
                                .clock
                                .wall_epoch_ms()
                                .map(|w| w.saturating_add(ms.round() as i64));
                            let timer_id = self.alloc_timer_id(None);
                            self.pending_timers.push(PendingTimer {
                                id: timer_id,
                                due_ms: self.clock.now_ms() + ms,
                                wall_due_epoch_ms,
                                owner_node: None,
                                send_id: id.clone(),
                                kind: TimerKind::Raise {
                                    event: ev_name.clone(),
                                    payload: payload.clone(),
                                },
                            });
                        } else {
                            self.internal_queue
                                .push_back(EngineEvent::internal(ev_name.clone(), payload.clone()));
                        }
                    } else {
                        host.on_send_to(target, ev_name, payload);
                    }
                }
                ActionDef::Log { expr } => {
                    self.logs.push(LogEntry {
                        label: None,
                        value: expr.clone(),
                    });
                }
                ActionDef::Assign(assign) => {
                    self.exec_assign(assign, event, host, actions)?;
                }
                ActionDef::SpawnChild {
                    id,
                    src,
                    input,
                    auto_forward,
                } => {
                    let token = InvokeToken(self.next_invoke_token);
                    self.next_invoke_token += 1;
                    let child_id = ChildId(id.clone());
                    if self.spawned_children.insert(child_id.clone(), token).is_some() {
                        effects.stop_children.push(child_id.clone());
                    }
                    effects.spawn_children.push(SpawnSpec {
                        token,
                        id: child_id,
                        src: src.clone(),
                        input: input.clone(),
                        auto_forward: *auto_forward,
                        context_snapshot: self.context.clone(),
                    });
                }
                ActionDef::StopChild { id } => {
                    let child_id = ChildId(id.clone());
                    self.spawned_children.remove(&child_id);
                    effects.stop_children.push(child_id);
                }
            }
        }
        Ok(())
    }

    fn eval_delay(
        &self,
        delay: &DelayRef,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<f64, ChartRuntimeError> {
        let ms = match delay {
            DelayRef::FixedMs(ms) => *ms as f64,
            DelayRef::Named(name) => host.eval_delay_named(name, &self.context, event)?,
            DelayRef::StarlarkSlot(slot) => host.eval_delay_slot(*slot, &self.context, event)?,
        };
        if !ms.is_finite() || ms < 0.0 {
            return Err(ChartRuntimeError::Execution(format!(
                "delay must be finite and >= 0, got {ms}"
            )));
        }
        Ok(ms)
    }

    fn eval_node_final_output(
        &self,
        node_id: NodeId,
        host: &dyn EngineHost,
    ) -> Result<Value, ChartRuntimeError> {
        let node = self.graph.node(node_id);
        match &node.final_output {
            Some(FinalOutput::Static(val)) => Ok(val.clone()),
            Some(FinalOutput::DynamicSlot(slot)) => {
                host.eval_final_output_slot(node.key.as_str(), *slot, &self.context)
            }
            None => Ok(Value::Null),
        }
    }

    fn alloc_timer_id(&mut self, owner_node: Option<NodeId>) -> TimerId {
        let id = TimerId(self.next_timer_id);
        self.next_timer_id += 1;
        self.active_timers.insert(id, owner_node);
        id
    }

    fn schedule_node_after_timers(
        &mut self,
        node_id: NodeId,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<(), ChartRuntimeError> {
        let empty = HashMap::new();
        self.schedule_node_after_timers_with_overrides(node_id, event, host, &empty)
    }

    fn schedule_node_after_timers_with_overrides(
        &mut self,
        node_id: NodeId,
        event: &EngineEvent,
        host: &dyn EngineHost,
        overrides: &HashMap<(NodeId, usize), (f64, Option<i64>)>,
    ) -> Result<(), ChartRuntimeError> {
        let after_defs = self.graph.node(node_id).after.clone();
        let state_id = self.graph.node(node_id).key.as_str().to_owned();
        for (after_index, after_def) in after_defs.into_iter().enumerate() {
            let (ms, wall_due_epoch_ms) =
                if let Some(&(persisted_rem, persisted_wall)) = overrides.get(&(node_id, after_index))
                {
                    (persisted_rem, persisted_wall)
                } else {
                    let ms = self.eval_delay(&after_def.delay, event, host)?;
                    let wall_due = self
                        .clock
                        .wall_epoch_ms()
                        .map(|w| w.saturating_add(ms.round() as i64));
                    (ms, wall_due)
                };
            let timer_id = self.alloc_timer_id(Some(node_id));
            self.pending_timers.push(PendingTimer {
                id: timer_id,
                due_ms: self.clock.now_ms() + ms,
                wall_due_epoch_ms,
                owner_node: Some(node_id),
                send_id: None,
                kind: TimerKind::After {
                    owner: node_id,
                    after_index,
                    state_id: state_id.clone(),
                    delay_ms: ms,
                },
            });
        }
        Ok(())
    }

    fn queue_node_invokes(&mut self, node_id: NodeId, effects: &mut StepEffects) {
        let node = self.graph.node(node_id);
        if node.invoke.is_empty() {
            return;
        }
        let state_key = node.key.as_str().to_owned();
        let ctx_snap = self.context.clone();
        for (ordinal, inv) in node.invoke.iter().enumerate() {
            let token = InvokeToken(self.next_invoke_token);
            self.next_invoke_token += 1;
            let invoke_id = inv.id.clone().unwrap_or_else(|| state_key.clone());
            self.active_invokes
                .entry(node_id)
                .or_default()
                .push(token);
            effects.start_invokes.push(InvokeSpec {
                token,
                owner_node: node_id,
                ordinal,
                invoke_id,
                state_key: state_key.clone(),
                service_name: inv.service_ref().as_service_name().to_owned(),
                effect: inv.effect.clone(),
                auto_forward: inv.auto_forward,
                branch_name: inv.branch_name.clone(),
                context_snapshot: ctx_snap.clone(),
            });
        }
    }
}

/// Checks whether an `anyhow::Error` carries a [`FatalAbort`] marker.
pub fn extract_fatal_abort(err: &anyhow::Error) -> Option<String> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<FatalAbort>().map(|f| f.0.clone()))
}
