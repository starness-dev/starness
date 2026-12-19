use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde_json::Value;
use starness_ir::{
    ActionDef, AssignRef, DelayRef, EmitPayload, FinalOutput, GuardRef, OutcomeDef, SendTarget,
    StateId, TransitionKind,
};

use super::clock::EngineClock;
use super::types::{
    ActorView, EngineEvent, EngineSnapshot, EventOrigin, FatalAbort, InvokeSpec, InvokeToken,
    IrGraph, MachineStatus, NodeId, StepEffects, StepReport, StopReason,
};
use crate::ChartRuntimeError;

const MAX_MICROSTEPS: usize = 1024;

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
    due_ms: f64,
    owner_node: Option<NodeId>,
    send_id: Option<String>,
    kind: TimerKind,
}

#[derive(Debug, Clone)]
struct SelectedTransition {
    source: NodeId,
    target: Option<NodeId>,
    reenter: bool,
    assign: Option<AssignRef>,
    actions: Vec<ActionDef>,
}

/// Pure Harel statechart macrostep engine executing directly over [`IrGraph`].
pub struct Engine {
    graph: Arc<IrGraph>,
    clock: Arc<dyn EngineClock>,
    status: MachineStatus,
    context: Value,
    output: Value,
    error: Option<String>,
    stop_reason: Option<StopReason>,
    active: HashSet<NodeId>,
    shallow_history: HashMap<NodeId, Vec<NodeId>>,
    deep_history: HashMap<NodeId, Vec<NodeId>>,
    emitted: Vec<Value>,
    logs: Vec<(Option<String>, Value)>,
    pending_timers: Vec<PendingTimer>,
    internal_queue: VecDeque<EngineEvent>,
    active_invokes: HashMap<NodeId, Vec<InvokeToken>>,
    next_invoke_token: u64,
    started: bool,
}

impl Engine {
    pub fn new(graph: Arc<IrGraph>, clock: Arc<dyn EngineClock>) -> Self {
        let context = graph.root_context.clone();
        Self {
            graph,
            clock,
            status: MachineStatus::Running,
            context,
            output: Value::Null,
            error: None,
            stop_reason: None,
            active: HashSet::new(),
            shallow_history: HashMap::new(),
            deep_history: HashMap::new(),
            emitted: Vec::new(),
            logs: Vec::new(),
            pending_timers: Vec::new(),
            internal_queue: VecDeque::new(),
            active_invokes: HashMap::new(),
            next_invoke_token: 1,
            started: false,
        }
    }

    pub fn graph(&self) -> &Arc<IrGraph> {
        &self.graph
    }

    pub fn clock(&self) -> &Arc<dyn EngineClock> {
        &self.clock
    }

    pub fn status(&self) -> MachineStatus {
        self.status
    }

    pub fn context(&self) -> &Value {
        &self.context
    }

    pub fn output(&self) -> &Value {
        &self.output
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn stop_reason(&self) -> Option<&StopReason> {
        self.stop_reason.as_ref()
    }

    pub fn is_done(&self) -> bool {
        self.status == MachineStatus::Done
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

    pub fn take_emitted(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.emitted)
    }

    pub fn take_logs(&mut self) -> Vec<(Option<String>, Value)> {
        std::mem::take(&mut self.logs)
    }

    pub fn view(&self, in_flight_invokes: usize) -> ActorView {
        ActorView {
            state_ids: self.active_leaf_full_ids(),
            status: self.status,
            output: self.output.clone(),
            error: self.error.clone(),
            stop_reason: self.stop_reason.clone(),
            in_flight_invokes,
        }
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        let mut history = HashMap::new();
        for (&compound_id, saved) in &self.shallow_history {
            if let Some(first) = saved.first() {
                history.insert(
                    self.graph.node(compound_id).key.as_str().to_owned(),
                    self.graph.node(*first).key.as_str().to_owned(),
                );
            }
        }
        EngineSnapshot {
            active_states: self.active_leaf_rel_ids(),
            history,
            context: self.context.clone(),
            status: self.status,
            output: self.output.clone(),
            error: self.error.clone(),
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
        self.status = MachineStatus::Stopped;
        self.error = Some(reason.clone());
        self.stop_reason = Some(StopReason::Aborted(reason));
        self.pending_timers.clear();
        self.internal_queue.clear();
        let mut cancel_invokes = Vec::new();
        for (_, tokens) in self.active_invokes.drain() {
            cancel_invokes.extend(tokens);
        }
        StepEffects {
            start_invokes: Vec::new(),
            cancel_invokes,
        }
    }

    pub fn fail(&mut self, message: String) -> StepEffects {
        self.status = MachineStatus::Error;
        self.error = Some(message.clone());
        self.stop_reason = Some(StopReason::Error(message));
        self.pending_timers.clear();
        self.internal_queue.clear();
        let mut cancel_invokes = Vec::new();
        for (_, tokens) in self.active_invokes.drain() {
            cancel_invokes.extend(tokens);
        }
        StepEffects {
            start_invokes: Vec::new(),
            cancel_invokes,
        }
    }

    pub fn stop(&mut self) -> StepEffects {
        if self.status == MachineStatus::Running {
            self.status = MachineStatus::Stopped;
            self.stop_reason = Some(StopReason::Cancelled);
        }
        self.pending_timers.clear();
        self.internal_queue.clear();
        let mut cancel_invokes = Vec::new();
        for (_, tokens) in self.active_invokes.drain() {
            cancel_invokes.extend(tokens);
        }
        StepEffects {
            start_invokes: Vec::new(),
            cancel_invokes,
        }
    }

    /// Starts the engine by entering the initial configuration and settling `always` / `on_done` / raised events.
    pub fn start(&mut self, host: &dyn EngineHost) -> Result<(StepReport, StepEffects), ChartRuntimeError> {
        if self.started {
            return Ok((
                StepReport {
                    actions: Vec::new(),
                    changed: false,
                    unhandled: false,
                },
                StepEffects::default(),
            ));
        }
        self.started = true;
        let Some(initial) = self.graph.root_initial_node() else {
            return Err(ChartRuntimeError::EngineCompile(format!(
                "machine `{}` missing initial state `{}`",
                self.graph.machine_id, self.graph.root_initial
            )));
        };
        let init_event = EngineEvent {
            event_type: "xstate.init".to_owned(),
            payload: Value::Null,
            origin: EventOrigin::Init,
            invoke_source: None,
            after_source: None,
        };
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
    /// Schedules `after` timers and queues `invoke` specs for currently active states.
    pub fn rehydrate(
        &mut self,
        snapshot: &EngineSnapshot,
        host: &dyn EngineHost,
    ) -> Result<(StepReport, StepEffects), ChartRuntimeError> {
        self.started = true;
        if !snapshot.context.is_null() {
            self.context = snapshot.context.clone();
        }
        self.status = MachineStatus::Running;
        self.error = None;
        self.stop_reason = None;
        self.output = snapshot.output.clone();

        for (compound_id, saved_child) in &snapshot.history {
            if let Some(parent_node) = self.graph.resolve_state_id(&StateId::new(compound_id)) {
                let child_node = self
                    .graph
                    .node(parent_node)
                    .children
                    .iter()
                    .copied()
                    .find(|cid| self.graph.node(*cid).key.as_str() == saved_child)
                    .or_else(|| {
                        let nested = format!(
                            "{}.{}",
                            self.graph.node(parent_node).dotted_rel,
                            saved_child
                        );
                        self.graph.resolve_rel_path(&nested)
                    })
                    .or_else(|| self.graph.resolve_state_id(&StateId::new(saved_child)));
                if let Some(cid) = child_node {
                    self.shallow_history.insert(parent_node, vec![cid]);
                    self.deep_history.insert(parent_node, vec![cid]);
                }
            }
        }

        let mut restored_nodes = HashSet::new();
        for raw_path in &snapshot.active_states {
            let rel = starness_ir::StatePath::parse(raw_path)
                .strip_machine_prefix(&self.graph.machine_id)
                .as_dotted();
            let resolved = self
                .graph
                .resolve_rel_path(&rel)
                .or_else(|| self.graph.resolve_state_id(&StateId::new(rel.as_str())));
            if let Some(nid) = resolved {
                self.add_descendants_to_enter(nid, &mut restored_nodes);
                let mut cur = self.graph.node(nid).parent;
                while let Some(p) = cur {
                    restored_nodes.insert(p);
                    cur = self.graph.node(p).parent;
                }
            }
        }

        if restored_nodes.is_empty() {
            return self.start(host);
        }

        let mut ordered: Vec<NodeId> = restored_nodes.into_iter().collect();
        ordered.sort_by_key(|id| (self.graph.node(*id).depth, *id));

        let init_event = EngineEvent {
            event_type: "xstate.init".to_owned(),
            payload: Value::Null,
            origin: EventOrigin::Init,
            invoke_source: None,
            after_source: None,
        };
        let mut effects = StepEffects::default();
        for node_id in ordered {
            self.active.insert(node_id);
            let node = self.graph.node(node_id);
            if node.is_final && node.parent.is_none() {
                let out = self.eval_node_final_output(node_id, host)?;
                self.status = MachineStatus::Done;
                self.stop_reason = Some(StopReason::Completed);
                self.output = if !out.is_null() {
                    out
                } else {
                    self.graph.root_output.clone().unwrap_or(Value::Null)
                };
            }
            self.schedule_node_after_timers(node_id, &init_event, host)?;
            self.queue_node_invokes(node_id, &mut effects);
        }

        Ok((
            StepReport {
                actions: Vec::new(),
                changed: false,
                unhandled: false,
            },
            effects,
        ))
    }

    /// Processes a single event through one complete macrostep (including `always`, `on_done`, and raised internal events).
    pub fn step(
        &mut self,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<(StepReport, StepEffects), ChartRuntimeError> {
        if self.status != MachineStatus::Running {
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
        if matched && self.status == MachineStatus::Running {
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
        if self.status != MachineStatus::Running {
            return None;
        }
        let mut best_idx: Option<usize> = None;
        for (idx, timer) in self.pending_timers.iter().enumerate() {
            if timer.due_ms <= now_ms {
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
            } => EngineEvent::after(owner, after_index, &state_id, delay_ms),
            TimerKind::Raise { event, payload } => EngineEvent::internal(event, payload),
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

    fn settle_microsteps(
        &mut self,
        host: &dyn EngineHost,
        actions: &mut Vec<String>,
        effects: &mut StepEffects,
    ) -> Result<(), ChartRuntimeError> {
        let mut steps = 0usize;
        loop {
            if self.status != MachineStatus::Running {
                break;
            }
            if steps >= MAX_MICROSTEPS {
                return Err(ChartRuntimeError::Execution(format!(
                    "exceeded max microsteps ({MAX_MICROSTEPS}) evaluating always/internal/on_done transitions"
                )));
            }
            steps += 1;

            if let Some(internal_ev) = self.internal_queue.pop_front() {
                let _ = self.handle_single_event(&internal_ev, host, actions, effects)?;
                continue;
            }

            let always_ev = EngineEvent::always();
            let always_selected = self.select_always_transitions(&always_ev, host)?;
            if !always_selected.is_empty() {
                self.execute_transitions(&always_selected, &always_ev, host, actions, effects)?;
                continue;
            }

            if let Some((done_node, done_ev)) = self.find_pending_done_state() {
                let mut selected = Vec::new();
                let node = self.graph.node(done_node);
                if let Some(outcome) = self.pick_outcome(&node.on_done, &done_ev, host)? {
                    selected.push(SelectedTransition {
                        source: done_node,
                        target: outcome
                            .target
                            .as_ref()
                            .and_then(|t| self.graph.resolve_target(done_node, t)),
                        reenter: outcome.reenter,
                        assign: outcome.assign.clone(),
                        actions: outcome.actions.clone(),
                    });
                }
                if !selected.is_empty() {
                    self.execute_transitions(&selected, &done_ev, host, actions, effects)?;
                    continue;
                }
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
        let selected = match event.origin {
            EventOrigin::DoneActor => {
                let Some((owner, ordinal)) = event.invoke_source else {
                    return Ok(false);
                };
                if !self.active.contains(&owner) {
                    return Ok(false);
                }
                let outcomes = self
                    .graph
                    .node(owner)
                    .invoke
                    .get(ordinal)
                    .map(|i| i.on_done.clone())
                    .unwrap_or_default();
                match self.pick_outcome(&outcomes, event, host)? {
                    Some(outcome) => vec![SelectedTransition {
                        source: owner,
                        target: outcome
                            .target
                            .as_ref()
                            .and_then(|t| self.graph.resolve_target(owner, t)),
                        reenter: outcome.reenter,
                        assign: outcome.assign.clone(),
                        actions: outcome.actions.clone(),
                    }],
                    None => return Ok(true),
                }
            }
            EventOrigin::ErrorActor => {
                let Some((owner, ordinal)) = event.invoke_source else {
                    return Ok(false);
                };
                if !self.active.contains(&owner) {
                    return Ok(false);
                }
                let outcomes = self
                    .graph
                    .node(owner)
                    .invoke
                    .get(ordinal)
                    .map(|i| i.on_error.clone())
                    .unwrap_or_default();
                match self.pick_outcome(&outcomes, event, host)? {
                    Some(outcome) => vec![SelectedTransition {
                        source: owner,
                        target: outcome
                            .target
                            .as_ref()
                            .and_then(|t| self.graph.resolve_target(owner, t)),
                        reenter: outcome.reenter,
                        assign: outcome.assign.clone(),
                        actions: outcome.actions.clone(),
                    }],
                    None => {
                        let msg = event
                            .payload
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("invoke failed")
                            .to_owned();
                        let cancel = self.fail(msg);
                        effects.cancel_invokes.extend(cancel.cancel_invokes);
                        return Ok(true);
                    }
                }
            }
            EventOrigin::After => {
                let Some((owner, after_index)) = event.after_source else {
                    return Ok(false);
                };
                if !self.active.contains(&owner) {
                    return Ok(false);
                }
                let outcomes = self
                    .graph
                    .node(owner)
                    .after
                    .get(after_index)
                    .map(|a| a.outcomes.clone())
                    .unwrap_or_default();
                match self.pick_outcome(&outcomes, event, host)? {
                    Some(outcome) => vec![SelectedTransition {
                        source: owner,
                        target: outcome
                            .target
                            .as_ref()
                            .and_then(|t| self.graph.resolve_target(owner, t)),
                        reenter: outcome.reenter,
                        assign: outcome.assign.clone(),
                        actions: outcome.actions.clone(),
                    }],
                    None => return Ok(false),
                }
            }
            EventOrigin::DoneState => {
                let mut found = Vec::new();
                for node_id in self.active_configuration() {
                    let node = self.graph.node(node_id);
                    if !node.on_done.is_empty()
                        && self.is_node_done(node_id)
                        && format!("xstate.done.state.{}", node.key) == event.event_type
                        && let Some(outcome) = self.pick_outcome(&node.on_done, event, host)?
                    {
                        found.push(SelectedTransition {
                            source: node_id,
                            target: outcome
                                .target
                                .as_ref()
                                .and_then(|t| self.graph.resolve_target(node_id, t)),
                            reenter: outcome.reenter,
                            assign: outcome.assign.clone(),
                            actions: outcome.actions.clone(),
                        });
                    }
                }
                found
            }
            EventOrigin::Always => self.select_always_transitions(event, host)?,
            EventOrigin::External | EventOrigin::Internal | EventOrigin::Init => {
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

    fn select_event_transitions(
        &self,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<(Vec<SelectedTransition>, bool), ChartRuntimeError> {
        let mut selected: Vec<SelectedTransition> = Vec::new();
        let mut forbidden = false;
        let leaves = self.active_leaf_nodes();

        for leaf in leaves {
            let mut cursor = Some(leaf);
            while let Some(node_id) = cursor {
                let node = self.graph.node(node_id);
                let mut handled_here = false;
                for tr in &node.on {
                    if tr.event != event.event_type {
                        continue;
                    }
                    match &tr.kind {
                        TransitionKind::Forbid => {
                            forbidden = true;
                            handled_here = true;
                            break;
                        }
                        TransitionKind::Transition {
                            target,
                            guard,
                            actions,
                            assign,
                            reenter,
                        } => {
                            let ok = match guard {
                                Some(g) => self.eval_guard(g, event, host)?,
                                None => true,
                            };
                            if ok {
                                let resolved = target
                                    .as_ref()
                                    .and_then(|t| self.graph.resolve_target(node_id, t));
                                // Avoid duplicating an ancestor transition already selected via a sibling leaf.
                                let duplicate = selected.iter().any(|existing| {
                                    existing.source == node_id
                                        && existing.target == resolved
                                        && existing.reenter == *reenter
                                });
                                if !duplicate {
                                    selected.push(SelectedTransition {
                                        source: node_id,
                                        target: resolved,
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
                    && let Some(outcome) = self.pick_outcome(&node.always, event, host)?
                {
                    let resolved = outcome
                        .target
                        .as_ref()
                        .and_then(|t| self.graph.resolve_target(node_id, t));
                    let duplicate = selected.iter().any(|existing| {
                        existing.source == node_id
                            && existing.target == resolved
                            && existing.reenter == outcome.reenter
                    });
                    if !duplicate {
                        selected.push(SelectedTransition {
                            source: node_id,
                            target: resolved,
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
        let mut accepted: Vec<SelectedTransition> = Vec::new();
        let mut accepted_exits: Vec<HashSet<NodeId>> = Vec::new();
        for cand in candidates {
            let cand_exit = self.compute_exit_set(&cand);
            let conflicts = accepted.iter().zip(accepted_exits.iter()).any(|(prev, prev_exit)| {
                if cand_exit.is_empty() || prev_exit.is_empty() {
                    return cand.source == prev.source && cand.target == prev.target;
                }
                cand_exit.iter().any(|n| prev_exit.contains(n))
            });
            if !conflicts {
                accepted_exits.push(cand_exit);
                accepted.push(cand);
            }
        }
        accepted
    }

    fn find_pending_done_state(&self) -> Option<(NodeId, EngineEvent)> {
        // Check deepest done compound/parallel states first.
        let mut nodes: Vec<NodeId> = self
            .active
            .iter()
            .copied()
            .filter(|id| {
                let n = self.graph.node(*id);
                !n.on_done.is_empty() && self.is_node_done(*id)
            })
            .collect();
        nodes.sort_by_key(|id| (std::cmp::Reverse(self.graph.node(*id).depth), *id));
        nodes.into_iter().next().map(|id| {
            let key = self.graph.node(id).key.as_str();
            (id, EngineEvent::done_state(key))
        })
    }

    fn is_node_done(&self, node_id: NodeId) -> bool {
        let node = self.graph.node(node_id);
        if node.is_compound {
            node.children
                .iter()
                .any(|cid| self.active.contains(cid) && self.graph.node(*cid).is_final)
        } else if node.is_parallel {
            !node.children.is_empty()
                && node
                    .children
                    .iter()
                    .all(|region| self.active.contains(region) && self.is_node_done(*region))
        } else {
            node.is_final
        }
    }

    fn pick_outcome<'a>(
        &self,
        outcomes: &'a [OutcomeDef],
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<Option<&'a OutcomeDef>, ChartRuntimeError> {
        for outcome in outcomes {
            let ok = match &outcome.guard {
                Some(g) => self.eval_guard(g, event, host)?,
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
        guard: &GuardRef,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<bool, ChartRuntimeError> {
        match guard {
            GuardRef::Named(name) => host.eval_guard_named(name, &self.context, event),
            GuardRef::StarlarkSlot(slot) => host.eval_guard_slot(*slot, &self.context, event),
            GuardRef::StateIn(state_id) => Ok(self.matches_state_id(state_id)),
            GuardRef::AllOf(items) => {
                for item in items {
                    if !self.eval_guard(item, event, host)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            GuardRef::AnyOf(items) => {
                for item in items {
                    if self.eval_guard(item, event, host)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            GuardRef::Not(inner) => Ok(!self.eval_guard(inner, event, host)?),
        }
    }

    fn compute_transition_domain(&self, tr: &SelectedTransition) -> Option<Option<NodeId>> {
        let target = tr.target?;
        let target_node = self.graph.node(target);
        let target_anchor = if target_node.is_history {
            target_node.parent.unwrap_or(target)
        } else {
            target
        };

        if !tr.reenter
            && !self.graph.node(tr.source).is_history
            && (target_anchor == tr.source || self.graph.is_descendant(target_anchor, tr.source))
        {
            // Self-transition without reenter when source == target: keep source active (internal).
            // Descendant transition without reenter: domain is source (exit/enter only inside source).
            return Some(Some(tr.source));
        }

        Some(self.graph.proper_lca(tr.source, target_anchor))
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
        // Special case: internal self-transition (`target == source && !reenter`) exits nothing.
        if !tr.reenter && tr.target == Some(tr.source) {
            exits.clear();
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
            if tr.target.is_none() {
                continue;
            }
            if !tr.reenter && tr.target == Some(tr.source) {
                continue;
            }
            exit_set.extend(self.compute_exit_set(tr));
            if let Some(target) = tr.target {
                let domain = self.compute_transition_domain(tr).flatten();
                self.add_target_and_ancestors_to_enter(target, domain, &mut enter_set);
            }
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
            self.exec_actions(&tr_actions, event, host, actions)?;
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
        let deep: Vec<NodeId> = self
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
        self.exec_actions(&exit_actions, event, host, actions)?;
        self.active.remove(&node_id);

        // Cancel `after` timers owned by this state.
        self.pending_timers
            .retain(|t| t.owner_node != Some(node_id));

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
            self.exec_actions(&entry_actions, event, host, actions)?;

            let node = self.graph.node(node_id);
            if node.is_final && node.parent.is_none() {
                let out = self.eval_node_final_output(node_id, host)?;
                self.status = MachineStatus::Done;
                self.stop_reason = Some(StopReason::Completed);
                self.output = if !out.is_null() {
                    out
                } else {
                    self.graph.root_output.clone().unwrap_or(Value::Null)
                };
            }

            self.schedule_node_after_timers(node_id, event, host)?;
            self.queue_node_invokes(node_id, effects);
        }
        Ok(())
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
                    for &rid in restored {
                        self.add_descendants_to_enter(rid, enter_set);
                        let mut cur = self.graph.node(rid).parent;
                        while let Some(anc) = cur {
                            if Some(anc) == domain {
                                break;
                            }
                            enter_set.insert(anc);
                            if self.graph.node(anc).is_parallel {
                                for &region in &self.graph.node(anc).children {
                                    if !self.subtree_intersects(region, enter_set) {
                                        self.add_descendants_to_enter(region, enter_set);
                                    }
                                }
                            }
                            cur = self.graph.node(anc).parent;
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
                self.add_descendants_to_enter(p, enter_set);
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
                    if !self.subtree_intersects(region, enter_set) {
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
                if !self.subtree_intersects(region, enter_set) {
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
                        self.pending_timers.push(PendingTimer {
                            due_ms: self.clock.now_ms() + ms,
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
                    self.pending_timers
                        .retain(|t| t.send_id.as_deref() != Some(send_id.as_str()));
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
                    let mut map = match &resolved {
                        Value::Object(m) => m.clone(),
                        Value::Null => serde_json::Map::new(),
                        other => {
                            let mut m = serde_json::Map::new();
                            m.insert("payload".to_owned(), other.clone());
                            m
                        }
                    };
                    map.insert("type".to_owned(), Value::String(ev_name.clone()));
                    self.emitted.push(Value::Object(map));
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
                            self.pending_timers.push(PendingTimer {
                                due_ms: self.clock.now_ms() + ms,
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
                    self.logs.push((None, expr.clone()));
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

    fn schedule_node_after_timers(
        &mut self,
        node_id: NodeId,
        event: &EngineEvent,
        host: &dyn EngineHost,
    ) -> Result<(), ChartRuntimeError> {
        let after_defs = self.graph.node(node_id).after.clone();
        let state_id = self.graph.node(node_id).key.as_str().to_owned();
        for (after_index, after_def) in after_defs.into_iter().enumerate() {
            let ms = self.eval_delay(&after_def.delay, event, host)?;
            self.pending_timers.push(PendingTimer {
                due_ms: self.clock.now_ms() + ms,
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
