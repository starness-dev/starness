//! Comprehensive `gstate`-inspired conformance suite for Starness's owned Harel engine.
//!
//! Covers:
//! - Configuration invariant oracle (`assert_valid_configuration`)
//! - Rehydration completeness matrix (`always`, `Final`, shallow/deep history, conflicts, partials)
//! - W3C SCXML / Harel semantics matrix (LCA order, `reenter`, `forbid`, parallel preemption,
//!   descendant-over-ancestor conflict resolution, `on_done`, `FinalOutput`, history, guards,
//!   multi-assign composition)
//! - Stale invoke/timer delivery, cancellation, `always` exhaustion, and Tokio concurrency stress.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use serde_json::{Value, json};
use starness_ir::{
    ActionDef, ActiveStateBody, AfterDef, AssignRef, CallableId, DelayRef, EffectSpec,
    FinalOutput, GuardRef, InvokeDef, MachineDef, MachineSchema, MachineSpans, OutcomeDef,
    SendTarget, StateId, StateKind, StateNodeDef, TransitionDef, TransitionKind, ValueExpr,
};
use starness_runtime::engine::{
    Engine, EngineClock, EngineEvent, EngineHost, EngineLifecycle, EngineSnapshot, IrGraph,
    MachineStatus, SimulatedClock,
};
use starness_runtime::{ChartRuntimeError, HostCallbacks, StarnessActor, StarnessSyncRunner};
use starness_starlark::compile_starlark_str;

/// Verifies every Harel / SCXML configuration invariant on `engine`.
fn assert_valid_configuration(engine: &Engine) {
    let graph = engine.graph();
    let active: HashSet<_> = engine.active_configuration().into_iter().collect();

    assert!(
        !active.is_empty(),
        "active configuration must never be empty (status={:?})",
        engine.status()
    );

    // 1. No active History pseudo-state ever lingers.
    for &nid in &active {
        let node = graph.node(nid);
        assert!(
            !node.is_history,
            "history pseudo-state `{}` must never remain active",
            node.dotted_rel
        );
    }

    // 2. Every active state's ancestors are active.
    for &nid in &active {
        let mut cur = graph.node(nid).parent;
        while let Some(p) = cur {
            assert!(
                active.contains(&p),
                "active node `{}` missing active ancestor `{}`",
                graph.node(nid).dotted_rel,
                graph.node(p).dotted_rel
            );
            cur = graph.node(p).parent;
        }
    }

    // 3. Root has exactly 1 active child (no sibling conflicts at root).
    let active_root_children: Vec<_> = graph
        .root_children
        .iter()
        .copied()
        .filter(|c| active.contains(c))
        .collect();
    assert_eq!(
        active_root_children.len(),
        1,
        "root must have exactly 1 active child, got {:?}",
        active_root_children
            .iter()
            .map(|id| graph.node(*id).dotted_rel.as_str())
            .collect::<Vec<_>>()
    );

    // 4. Every active Compound has exactly 1 active child; every active Parallel has ALL regions active.
    for &nid in &active {
        let node = graph.node(nid);
        if node.is_compound {
            let active_children: Vec<_> = node
                .children
                .iter()
                .copied()
                .filter(|c| active.contains(c))
                .collect();
            assert_eq!(
                active_children.len(),
                1,
                "compound `{}` must have exactly 1 active child, got {:?}",
                node.dotted_rel,
                active_children
                    .iter()
                    .map(|id| graph.node(*id).dotted_rel.as_str())
                    .collect::<Vec<_>>()
            );
        } else if node.is_parallel {
            for &region in &node.children {
                assert!(
                    active.contains(&region),
                    "parallel `{}` missing active region `{}`",
                    node.dotted_rel,
                    graph.node(region).dotted_rel
                );
            }
        }
    }
}

type GuardSlotFn = Box<dyn Fn(&Value, &EngineEvent) -> Result<bool, String> + Send>;
type AssignSlotFn = Box<dyn Fn(&Value, &EngineEvent) -> Value + Send>;
type FinalSlotFn = Box<dyn Fn(&Value) -> Value + Send>;

#[derive(Default)]
struct RecordingHost {
    log: Mutex<Vec<String>>,
    guards: Mutex<HashMap<String, Result<bool, String>>>,
    slot_assigns: Mutex<HashMap<usize, AssignSlotFn>>,
    slot_guards: Mutex<HashMap<usize, GuardSlotFn>>,
    final_slots: Mutex<HashMap<usize, FinalSlotFn>>,
}

impl RecordingHost {
    fn new() -> Self {
        Self::default()
    }

    fn set_guard(&self, name: &str, result: Result<bool, String>) {
        self.guards.lock().unwrap().insert(name.to_owned(), result);
    }

    fn set_assign_slot<F>(&self, slot: usize, f: F)
    where
        F: Fn(&Value, &EngineEvent) -> Value + Send + 'static,
    {
        self.slot_assigns.lock().unwrap().insert(slot, Box::new(f));
    }

    fn set_final_slot<F>(&self, slot: usize, f: F)
    where
        F: Fn(&Value) -> Value + Send + 'static,
    {
        self.final_slots.lock().unwrap().insert(slot, Box::new(f));
    }

    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl EngineHost for RecordingHost {
    fn eval_guard_named(
        &self,
        name: &str,
        _ctx: &Value,
        _event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError> {
        match self.guards.lock().unwrap().get(name) {
            Some(Ok(b)) => Ok(*b),
            Some(Err(msg)) => Err(ChartRuntimeError::Execution(msg.clone())),
            None => Ok(false),
        }
    }

    fn eval_guard_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError> {
        let guard_map = self.slot_guards.lock().unwrap();
        let Some(f) = guard_map.get(&slot.0) else {
            return Err(ChartRuntimeError::Execution(format!("missing guard slot {slot}")));
        };
        f(ctx, event).map_err(ChartRuntimeError::Execution)
    }

    fn eval_assign_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError> {
        let map = self.slot_assigns.lock().unwrap();
        let Some(f) = map.get(&slot.0) else {
            return Err(ChartRuntimeError::Execution(format!("missing assign slot {slot}")));
        };
        Ok(f(ctx, event))
    }

    fn eval_action_named(
        &self,
        name: &str,
        _ctx: &mut Value,
        _event: &EngineEvent,
    ) -> Result<(), ChartRuntimeError> {
        self.log.lock().unwrap().push(name.to_owned());
        Ok(())
    }

    fn eval_emit_slot(
        &self,
        _slot: CallableId,
        _ctx: &Value,
        _event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError> {
        Ok(Value::Null)
    }

    fn eval_delay_named(
        &self,
        _name: &str,
        _ctx: &Value,
        _event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError> {
        Ok(10.0)
    }

    fn eval_delay_slot(
        &self,
        _slot: CallableId,
        _ctx: &Value,
        _event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError> {
        Ok(10.0)
    }

    fn eval_final_output_slot(
        &self,
        _state_key: &str,
        slot: CallableId,
        ctx: &Value,
    ) -> Result<Value, ChartRuntimeError> {
        let map = self.final_slots.lock().unwrap();
        let Some(f) = map.get(&slot.0) else {
            return Ok(Value::Null);
        };
        Ok(f(ctx))
    }

    fn on_emitted(&self, _event: &str, _payload: &Value) {}
    fn on_send_to(&self, _target: &SendTarget, _event: &str, _payload: &Value) {}
}

fn node(kind: StateKind) -> StateNodeDef {
    StateNodeDef {
        kind,
        tags: Vec::new(),
        meta: None,
        description: None,
        span: None,
    }
}

fn atomic(
    entry: Vec<ActionDef>,
    exit: Vec<ActionDef>,
    on: Vec<TransitionDef>,
    always: Vec<OutcomeDef>,
    after: Vec<AfterDef>,
    invoke: Vec<InvokeDef>,
) -> StateNodeDef {
    node(StateKind::Atomic(ActiveStateBody {
        entry,
        exit,
        on,
        always,
        after,
        invoke,
    }))
}

fn compound(
    initial: &str,
    states: IndexMap<StateId, StateNodeDef>,
    body: ActiveStateBody,
    on_done: Vec<OutcomeDef>,
) -> StateNodeDef {
    node(StateKind::Compound {
        initial: StateId::new(initial),
        states,
        body,
        on_done,
    })
}

fn parallel(
    states: IndexMap<StateId, StateNodeDef>,
    body: ActiveStateBody,
    on_done: Vec<OutcomeDef>,
) -> StateNodeDef {
    node(StateKind::Parallel {
        states,
        body,
        on_done,
    })
}

fn final_node(output: Option<FinalOutput>) -> StateNodeDef {
    node(StateKind::Final {
        entry: Vec::new(),
        exit: Vec::new(),
        output,
    })
}

fn history_node(deep: bool, default_target: Option<&str>) -> StateNodeDef {
    node(StateKind::History {
        deep,
        default_target: default_target.map(StateId::new),
    })
}

fn machine(id: &str, initial: &str, context: Value, states: IndexMap<StateId, StateNodeDef>) -> MachineDef {
    MachineDef {
        id: id.into(),
        initial: StateId::new(initial),
        context,
        states,
        output: None,
        description: None,
        budget: None,
        schema: MachineSchema::default(),
        span: None,
        spans: MachineSpans::default(),
    }
}

fn after_ms(ms: u64, outcomes: Vec<OutcomeDef>) -> AfterDef {
    AfterDef {
        delay: DelayRef::FixedMs(ms),
        outcomes,
        span: None,
    }
}

fn tr(event: &str, target: Option<&str>, reenter: bool) -> TransitionDef {
    TransitionDef {
        event: event.to_owned(),
        kind: TransitionKind::Transition {
            targets: target.map(StateId::new).into_iter().collect(),
            guard: None,
            actions: Vec::new(),
            assign: None,
            reenter,
        },
        description: None,
        span: None,
    }
}

fn tr_with(
    event: &str,
    target: Option<&str>,
    guard: Option<GuardRef>,
    assign: Option<AssignRef>,
    actions: Vec<ActionDef>,
    reenter: bool,
) -> TransitionDef {
    TransitionDef {
        event: event.to_owned(),
        kind: TransitionKind::Transition {
            targets: target.map(StateId::new).into_iter().collect(),
            guard,
            actions,
            assign,
            reenter,
        },
        description: None,
        span: None,
    }
}

fn forbid_ev(event: &str) -> TransitionDef {
    TransitionDef {
        event: event.to_owned(),
        kind: TransitionKind::Forbid,
        description: None,
        span: None,
    }
}

fn outcome(target: &str, guard: Option<GuardRef>, actions: Vec<ActionDef>) -> OutcomeDef {
    OutcomeDef {
        targets: vec![StateId::new(target)],
        guard,
        actions,
        assign: None,
        reenter: false,
        description: None,
        span: None,
    }
}

fn inv(id: &str, on_done: Vec<OutcomeDef>, on_error: Vec<OutcomeDef>) -> InvokeDef {
    InvokeDef {
        id: Some(id.to_owned()),
        effect: EffectSpec::Custom {
            service: id.to_owned(),
            input: ValueExpr::null(),
        },
        on_done,
        on_error,
        auto_forward: false,
        branch_name: None,
        span: None,
    }
}

fn new_engine(ir: MachineDef) -> (Engine, Arc<SimulatedClock>) {
    let graph = Arc::new(IrGraph::from_ir(&ir));
    let clock = Arc::new(SimulatedClock::new());
    (Engine::new(graph, clock.clone()), clock)
}

fn snap(active_states: &[&str], history: &[(&str, &str)], context: Value) -> EngineSnapshot {
    EngineSnapshot {
        active_states: active_states.iter().map(|s| (*s).to_owned()).collect(),
        history: history
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        deep_history: HashMap::new(),
        context,
        lifecycle: EngineLifecycle::Running,
        pending_timers: Vec::new(),
        pending_raises: Vec::new(),
    }
}

fn build_rich_rehydrate_ir() -> MachineDef {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1_a"),
        atomic(
            vec![ActionDef::Named("enter_r1_a".into())],
            vec![ActionDef::Named("exit_r1_a".into())],
            vec![tr("R1_NEXT", Some("r1_b"), false)],
            vec![],
            vec![],
            vec![inv("svc_r1", vec![outcome("r1_done", None, vec![])], vec![])],
        ),
    );
    r1_states.insert(
        StateId::new("r1_b"),
        atomic(
            vec![ActionDef::Named("enter_r1_b".into())],
            vec![],
            vec![tr("R1_FINISH", Some("r1_done"), false)],
            vec![],
            vec![],
            vec![],
        ),
    );
    r1_states.insert(StateId::new("r1_done"), final_node(None));

    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2_a"),
        atomic(
            vec![ActionDef::Named("enter_r2_a".into())],
            vec![],
            vec![tr("R2_FINISH", Some("r2_done"), false)],
            vec![],
            vec![after_ms(50, vec![outcome("r2_done", None, vec![])])],
            vec![],
        ),
    );
    r2_states.insert(StateId::new("r2_done"), final_node(None));

    let mut par_regions = IndexMap::new();
    par_regions.insert(
        StateId::new("r1"),
        compound("r1_a", r1_states, Default::default(), vec![]),
    );
    par_regions.insert(
        StateId::new("r2"),
        compound("r2_a", r2_states, Default::default(), vec![]),
    );

    let mut inner_states = IndexMap::new();
    inner_states.insert(
        StateId::new("inner_a"),
        atomic(
            vec![ActionDef::Named("enter_inner_a".into())],
            vec![],
            vec![tr("INNER_NEXT", Some("inner_b"), false)],
            vec![],
            vec![],
            vec![],
        ),
    );
    inner_states.insert(
        StateId::new("inner_b"),
        atomic(
            vec![ActionDef::Named("enter_inner_b".into())],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        ),
    );

    let mut work_states = IndexMap::new();
    work_states.insert(StateId::new("work_h"), history_node(false, Some("inner")));
    work_states.insert(StateId::new("work_dh"), history_node(true, Some("inner")));
    work_states.insert(
        StateId::new("inner"),
        compound("inner_a", inner_states, Default::default(), vec![]),
    );
    work_states.insert(
        StateId::new("always_hop"),
        atomic(
            vec![ActionDef::Named("enter_always_hop".into())],
            vec![],
            vec![],
            vec![outcome("inner", None, vec![ActionDef::Named("hop_act".into())])],
            vec![],
            vec![inv("should_not_start", vec![], vec![])],
        ),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("work"),
        compound(
            "inner",
            work_states,
            ActiveStateBody {
                on: vec![
                    tr("PAUSE", Some("paused"), false),
                    tr("GO_PAR", Some("par"), false),
                ],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(
        StateId::new("par"),
        parallel(
            par_regions,
            ActiveStateBody {
                on: vec![tr("ABORT_PAR", Some("paused"), false)],
                ..Default::default()
            },
            vec![outcome("done", None, vec![])],
        ),
    );
    states.insert(
        StateId::new("paused"),
        atomic(
            vec![ActionDef::Named("enter_paused".into())],
            vec![],
            vec![
                tr("RESUME_S", Some("work_h"), false),
                tr("RESUME_D", Some("work_dh"), false),
                tr("DONE", Some("done"), false),
            ],
            vec![],
            vec![],
            vec![],
        ),
    );
    states.insert(
        StateId::new("done"),
        final_node(Some(FinalOutput::Static(json!({"ok": true})))),
    );

    machine("rich", "work", json!({"n": 0}), states)
}

// ============================================================================
// Rehydration Completeness Matrix
// ============================================================================

#[test]
fn rehydrate_empty_unknown_partial_and_conflicting_snapshots() {
    let ir = build_rich_rehydrate_ir();
    let host = RecordingHost::new();

    // Empty active states -> falls back to start().
    let (mut e, _) = new_engine(ir.clone());
    e.rehydrate(&snap(&[], &[], json!({"n": 5})), &host).unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["work.inner.inner_a"]);
    assert_eq!(e.context()["n"], json!(5));

    // Unknown active states -> falls back to start().
    let (mut e, _) = new_engine(ir.clone());
    e.rehydrate(&snap(&["does.not.exist", "ghost"], &[], json!({"n": 6})), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["work.inner.inner_a"]);

    // Partial compound -> completes initial child.
    let (mut e, _) = new_engine(ir.clone());
    e.rehydrate(&snap(&["work"], &[], json!({"n": 7})), &host).unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["work.inner.inner_a"]);

    // Parent + non-initial child in either order -> preserves non-initial child.
    let (mut e, _) = new_engine(ir.clone());
    e.rehydrate(&snap(&["work", "work.inner.inner_b"], &[], json!({"n": 8})), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["work.inner.inner_b"]);

    // Partial parallel -> completes missing orthogonal region.
    let (mut e, _) = new_engine(ir.clone());
    e.rehydrate(&snap(&["par.r1.r1_b"], &[], json!({"n": 9})), &host).unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1_b", "par.r2.r2_a"]);

    // Conflicting siblings inside compound + root -> resolves to valid single configuration.
    let (mut e, _) = new_engine(ir.clone());
    e.rehydrate(
        &snap(
            &["work.inner.inner_a", "work.inner.inner_b", "paused"],
            &[],
            json!({"n": 10}),
        ),
        &host,
    )
    .unwrap();
    assert_valid_configuration(&e);

    // History pseudo-state in active_states never lingers.
    let (mut e, _) = new_engine(ir.clone());
    e.rehydrate(
        &snap(&["work.work_dh"], &[("work", "inner_b")], json!({"n": 11})),
        &host,
    )
    .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["work.inner.inner_b"]);

    // Non-object context falls back to root_context object.
    let (mut e, _) = new_engine(ir);
    e.rehydrate(&snap(&["paused"], &[], json!("corrupted")), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.context(), &json!({"n": 0}));
}

#[test]
fn rehydrate_settles_always_without_rerunning_existing_entry_or_leaking_invoke() {
    let ir = build_rich_rehydrate_ir();
    let host = RecordingHost::new();
    let (mut e, _) = new_engine(ir);

    let (_report, effects) = e
        .rehydrate(&snap(&["work.always_hop"], &[], json!({"n": 1})), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["work.inner.inner_a"]);
    let log = host.take_log();
    assert!(
        !log.contains(&"enter_always_hop".to_owned()),
        "rehydrated state entry must not re-run: {log:?}"
    );
    assert!(
        log.contains(&"hop_act".to_owned()) && log.contains(&"enter_inner_a".to_owned()),
        "newly entered target must run transition + entry actions: {log:?}"
    );
    assert!(
        effects.start_invokes.is_empty(),
        "exited always_hop must not leak invoke starts"
    );
    assert_eq!(e.active_invoke_count(), 0);
}

#[test]
fn rehydrate_always_exhaustion_fails_and_cancels_invokes_cleanly() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("a"),
        atomic(
            vec![],
            vec![],
            vec![],
            vec![outcome("b", None, vec![])],
            vec![],
            vec![inv("work_a", vec![], vec![])],
        ),
    );
    states.insert(
        StateId::new("b"),
        atomic(
            vec![],
            vec![],
            vec![],
            vec![outcome("a", None, vec![])],
            vec![],
            vec![inv("work_b", vec![], vec![])],
        ),
    );
    let ir = machine("loop_rehydrate", "a", json!({}), states);
    let (mut e, _) = new_engine(ir);
    let host = RecordingHost::new();
    let err = e
        .rehydrate(&snap(&["a"], &[], json!({})), &host)
        .expect_err("always cycle must error");
    assert!(err.to_string().contains("max microsteps"));
    assert_eq!(e.status(), MachineStatus::Error);
    assert!(matches!(e.lifecycle(), EngineLifecycle::Failed { .. }));
    assert!(e.stop_reason().is_none());
    assert_eq!(e.active_invoke_count(), 0);
    assert!(e.next_timer_due_ms().is_none());
}

#[test]
fn rehydrate_into_final_preserves_output_and_rejects_events() {
    let ir = build_rich_rehydrate_ir();
    let host = RecordingHost::new();
    let (mut e, _) = new_engine(ir);

    e.rehydrate(
        &EngineSnapshot {
            active_states: vec!["done".into()],
            history: Default::default(),
            deep_history: Default::default(),
            context: json!({"n": 42}),
            lifecycle: EngineLifecycle::Done {
                output: json!({"custom": "saved"}),
            },
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
        },
        &host,
    )
    .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.status(), MachineStatus::Done);
    assert_eq!(e.output(), &json!({"ok": true}));

    let (report, _) = e
        .step(&EngineEvent::external("PAUSE", Value::Null), &host)
        .unwrap();
    assert!(report.unhandled);
    assert!(!report.changed);
    assert_eq!(e.active_leaf_rel_ids(), vec!["done"]);
}

#[test]
fn rehydrate_round_trips_both_shallow_and_deep_history() {
    let ir = build_rich_rehydrate_ir();
    let host = RecordingHost::new();
    let (mut e1, _) = new_engine(ir.clone());
    e1.start(&host).unwrap();
    e1.step(&EngineEvent::external("INNER_NEXT", Value::Null), &host)
        .unwrap();
    assert_eq!(e1.active_leaf_rel_ids(), vec!["work.inner.inner_b"]);
    e1.step(&EngineEvent::external("PAUSE", Value::Null), &host)
        .unwrap();
    assert_eq!(e1.active_leaf_rel_ids(), vec!["paused"]);

    let captured = e1.snapshot();
    assert_eq!(captured.history.get("work").map(String::as_str), Some("inner"));
    assert_eq!(
        captured.deep_history.get("work").cloned(),
        Some(vec!["work.inner.inner_b".to_owned()])
    );

    // Shallow resume enters `inner.inner_a` (initial child of `inner`).
    let (mut e_shallow, _) = new_engine(ir.clone());
    e_shallow.rehydrate(&captured, &host).unwrap();
    e_shallow
        .step(&EngineEvent::external("RESUME_S", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e_shallow);
    assert_eq!(e_shallow.active_leaf_rel_ids(), vec!["work.inner.inner_a"]);

    // Deep resume restores `inner.inner_b`.
    let (mut e_deep, _) = new_engine(ir);
    e_deep.rehydrate(&captured, &host).unwrap();
    e_deep
        .step(&EngineEvent::external("RESUME_D", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e_deep);
    assert_eq!(e_deep.active_leaf_rel_ids(), vec!["work.inner.inner_b"]);
}

// ============================================================================
// W3C SCXML / Harel Semantics Matrix
// ============================================================================

#[test]
fn lca_exit_entry_order_reenter_vs_internal_self_transition() {
    let mut a_states = IndexMap::new();
    a_states.insert(
        StateId::new("a1"),
        atomic(
            vec![ActionDef::Named("enter_a1".into())],
            vec![ActionDef::Named("exit_a1".into())],
            vec![],
            vec![],
            vec![],
            vec![],
        ),
    );
    let mut b_states = IndexMap::new();
    b_states.insert(
        StateId::new("b1"),
        atomic(
            vec![ActionDef::Named("enter_b1".into())],
            vec![ActionDef::Named("exit_b1".into())],
            vec![],
            vec![],
            vec![],
            vec![],
        ),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("a"),
        compound(
            "a1",
            a_states,
            ActiveStateBody {
                entry: vec![ActionDef::Named("enter_a".into())],
                exit: vec![ActionDef::Named("exit_a".into())],
                on: vec![
                    tr_with(
                        "INTERNAL",
                        Some("a"),
                        None,
                        None,
                        vec![ActionDef::Named("act_internal".into())],
                        false,
                    ),
                    tr_with(
                        "TARGETLESS",
                        None,
                        None,
                        None,
                        vec![ActionDef::Named("act_targetless".into())],
                        false,
                    ),
                    tr_with(
                        "REENTER",
                        Some("a"),
                        None,
                        None,
                        vec![ActionDef::Named("act_reenter".into())],
                        true,
                    ),
                    tr_with(
                        "TO_B",
                        Some("b"),
                        None,
                        None,
                        vec![ActionDef::Named("act_to_b".into())],
                        false,
                    ),
                ],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(
        StateId::new("b"),
        compound(
            "b1",
            b_states,
            ActiveStateBody {
                entry: vec![ActionDef::Named("enter_b".into())],
                exit: vec![ActionDef::Named("exit_b".into())],
                ..Default::default()
            },
            vec![],
        ),
    );
    let ir = machine("lca", "a", json!({}), states);

    let host = RecordingHost::new();
    let (mut e, _) = new_engine(ir);
    e.start(&host).unwrap();
    assert_eq!(host.take_log(), vec!["enter_a", "enter_a1"]);

    e.step(&EngineEvent::external("INTERNAL", Value::Null), &host)
        .unwrap();
    assert_eq!(host.take_log(), vec!["exit_a1", "act_internal", "enter_a1"]);

    e.step(&EngineEvent::external("TARGETLESS", Value::Null), &host)
        .unwrap();
    assert_eq!(host.take_log(), vec!["act_targetless"]);

    e.step(&EngineEvent::external("REENTER", Value::Null), &host)
        .unwrap();
    assert_eq!(
        host.take_log(),
        vec!["exit_a1", "exit_a", "act_reenter", "enter_a", "enter_a1"]
    );

    e.step(&EngineEvent::external("TO_B", Value::Null), &host)
        .unwrap();
    assert_eq!(
        host.take_log(),
        vec!["exit_a1", "exit_a", "act_to_b", "enter_b", "enter_b1"]
    );
    assert_valid_configuration(&e);
}

#[test]
fn forbid_blocks_ancestor_without_blocking_orthogonal_parallel_region() {
    for forbid_in_first in [true, false] {
        let r1_on = if forbid_in_first {
            vec![forbid_ev("PING")]
        } else {
            vec![tr("PING", Some("r1_b"), false)]
        };
        let r2_on = if forbid_in_first {
            vec![tr("PING", Some("r2_b"), false)]
        } else {
            vec![forbid_ev("PING")]
        };

        let mut r1_states = IndexMap::new();
        r1_states.insert(StateId::new("r1_a"), atomic(vec![], vec![], r1_on, vec![], vec![], vec![]));
        r1_states.insert(StateId::new("r1_b"), atomic(vec![], vec![], vec![], vec![], vec![], vec![]));

        let mut r2_states = IndexMap::new();
        r2_states.insert(StateId::new("r2_a"), atomic(vec![], vec![], r2_on, vec![], vec![], vec![]));
        r2_states.insert(StateId::new("r2_b"), atomic(vec![], vec![], vec![], vec![], vec![], vec![]));

        let mut regions = IndexMap::new();
        regions.insert(StateId::new("r1"), compound("r1_a", r1_states, Default::default(), vec![]));
        regions.insert(StateId::new("r2"), compound("r2_a", r2_states, Default::default(), vec![]));

        let mut states = IndexMap::new();
        states.insert(
            StateId::new("par"),
            parallel(
                regions,
                ActiveStateBody {
                    on: vec![tr("PING", Some("escaped"), false)],
                    ..Default::default()
                },
                vec![],
            ),
        );
        states.insert(StateId::new("escaped"), StateNodeDef::atomic());

        let ir = machine("forbid_par", "par", json!({}), states);
        let host = RecordingHost::new();
        let (mut e, _) = new_engine(ir);
        e.start(&host).unwrap();

        let (report, _) = e
            .step(&EngineEvent::external("PING", Value::Null), &host)
            .unwrap();
        assert!(!report.unhandled);
        assert_valid_configuration(&e);
        if forbid_in_first {
            assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1_a", "par.r2.r2_b"]);
        } else {
            assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1_b", "par.r2.r2_a"]);
        }
    }
}

#[test]
fn parallel_descendant_beats_ancestor_bubbled_from_sibling_region() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(StateId::new("r1_a"), StateNodeDef::atomic());
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2_a"),
        atomic(
            vec![],
            vec![],
            vec![tr("BUMP", Some("r2_b"), false)],
            vec![],
            vec![],
            vec![],
        ),
    );
    r2_states.insert(StateId::new("r2_b"), StateNodeDef::atomic());

    let mut regions = IndexMap::new();
    regions.insert(StateId::new("r1"), compound("r1_a", r1_states, Default::default(), vec![]));
    regions.insert(StateId::new("r2"), compound("r2_a", r2_states, Default::default(), vec![]));

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            ActiveStateBody {
                on: vec![tr("BUMP", Some("escaped"), false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(StateId::new("escaped"), StateNodeDef::atomic());
    let ir = machine("par_precedence", "par", json!({}), states);

    let host = RecordingHost::new();
    let (mut e, _) = new_engine(ir);
    e.start(&host).unwrap();

    e.step(&EngineEvent::external("BUMP", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1_a", "par.r2.r2_b"]);
}

#[test]
fn parallel_exit_cancels_sibling_region_invoke_and_timer() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1_a"),
        atomic(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![after_ms(25, vec![outcome("timeout_target", None, vec![])])],
            vec![inv("r1_svc", vec![outcome("timeout_target", None, vec![])], vec![])],
        ),
    );
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2_a"),
        atomic(
            vec![],
            vec![],
            vec![tr("EXIT_PAR", Some("exited"), false)],
            vec![],
            vec![],
            vec![],
        ),
    );
    let mut regions = IndexMap::new();
    regions.insert(StateId::new("r1"), compound("r1_a", r1_states, Default::default(), vec![]));
    regions.insert(StateId::new("r2"), compound("r2_a", r2_states, Default::default(), vec![]));

    let mut states = IndexMap::new();
    states.insert(StateId::new("par"), parallel(regions, Default::default(), vec![]));
    states.insert(StateId::new("exited"), StateNodeDef::atomic());
    states.insert(StateId::new("timeout_target"), StateNodeDef::atomic());
    let ir = machine("par_cancel", "par", json!({}), states);

    let host = RecordingHost::new();
    let (mut e, clock) = new_engine(ir);
    let (_, start_fx) = e.start(&host).unwrap();
    let tok = start_fx.start_invokes[0].token;

    let (_, exit_fx) = e
        .step(&EngineEvent::external("EXIT_PAR", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["exited"]);
    assert_eq!(exit_fx.cancel_invokes, vec![tok]);
    assert_eq!(e.active_invoke_count(), 0);
    clock.advance_ms(100.0);
    assert!(e.pop_due_timer(clock.now_ms()).is_none());
}

#[test]
fn parallel_on_done_waits_for_all_regions_and_nested_done_skips_guarded_inner() {
    let ir = build_rich_rehydrate_ir();
    let host = RecordingHost::new();
    let (mut e, _) = new_engine(ir);
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("GO_PAR", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("R1_NEXT", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("R1_FINISH", Value::Null), &host)
        .unwrap();
    assert_eq!(e.status(), MachineStatus::Running);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1_done", "par.r2.r2_a"]);

    e.step(&EngineEvent::external("R2_FINISH", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.status(), MachineStatus::Done);
    assert_eq!(e.output(), &json!({"ok": true}));

    // Nested compound where inner `on_done` guard is FALSE must still allow outer `on_done` to fire.
    let mut p1_states = IndexMap::new();
    p1_states.insert(StateId::new("p1_done"), final_node(None));
    let mut outer_par_states = IndexMap::new();
    outer_par_states.insert(
        StateId::new("p1"),
        compound(
            "p1_done",
            p1_states,
            Default::default(),
            vec![outcome(
                "never",
                Some(GuardRef::Named("inner_allow".into())),
                vec![],
            )],
        ),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("outer"),
        parallel(
            outer_par_states,
            Default::default(),
            vec![outcome("all_done", None, vec![])],
        ),
    );
    states.insert(StateId::new("never"), StateNodeDef::atomic());
    states.insert(
        StateId::new("all_done"),
        final_node(Some(FinalOutput::DynamicSlot(CallableId(99)))),
    );
    let nested_ir = machine("nested_done", "outer", json!({"v": 21}), states);
    let host = RecordingHost::new();
    host.set_guard("inner_allow", Ok(false));
    host.set_final_slot(99, |ctx| json!({"doubled": ctx["v"].as_i64().unwrap() * 2}));
    let (mut e, _) = new_engine(nested_ir);
    e.start(&host).unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.status(), MachineStatus::Done);
    assert_eq!(e.output(), &json!({"doubled": 42}));
}

#[test]
fn guards_state_in_combinators_error_handling_and_multi_assign_composition() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1_idle"),
        atomic(vec![], vec![], vec![tr("ARM", Some("r1_armed"), false)], vec![], vec![], vec![]),
    );
    r1_states.insert(StateId::new("r1_armed"), StateNodeDef::atomic());

    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2_wait"),
        atomic(
            vec![],
            vec![],
            vec![
                tr_with(
                    "FIRE",
                    Some("r2_fired"),
                    Some(GuardRef::AllOf(vec![
                        GuardRef::StateIn(StateId::new("r1_armed")),
                        GuardRef::AnyOf(vec![
                            GuardRef::Not(Box::new(GuardRef::Named("blocked".into()))),
                            GuardRef::Named("override".into()),
                        ]),
                    ])),
                    Some(AssignRef::StarlarkSlot(CallableId(1))),
                    vec![ActionDef::Named("fired_action".into())],
                    false,
                ),
                tr_with(
                    "MAYBE_FAIL",
                    Some("r2_fired"),
                    Some(GuardRef::Named("explodes".into())),
                    Some(AssignRef::StarlarkSlot(CallableId(2))),
                    vec![],
                    false,
                ),
            ],
            vec![],
            vec![],
            vec![],
        ),
    );
    r2_states.insert(
        StateId::new("r2_fired"),
        atomic(
            vec![],
            vec![],
            vec![tr_with(
                "STEP2",
                Some("r2_done"),
                None,
                Some(AssignRef::StarlarkSlot(CallableId(2))),
                vec![],
                false,
            )],
            vec![],
            vec![],
            vec![],
        ),
    );
    r2_states.insert(StateId::new("r2_done"), StateNodeDef::atomic());

    let mut regions = IndexMap::new();
    regions.insert(StateId::new("r1"), compound("r1_idle", r1_states, Default::default(), vec![]));
    regions.insert(StateId::new("r2"), compound("r2_wait", r2_states, Default::default(), vec![]));
    let mut states = IndexMap::new();
    states.insert(StateId::new("par"), parallel(regions, Default::default(), vec![]));
    let ir = machine("guards_assign", "par", json!({"log": []}), states);

    let host = RecordingHost::new();
    host.set_guard("blocked", Ok(false));
    host.set_guard("override", Ok(false));
    host.set_guard("explodes", Err("boom guard".into()));
    host.set_assign_slot(1, |ctx, _| {
        let mut arr = ctx["log"].as_array().cloned().unwrap_or_default();
        arr.push(json!("a1"));
        json!({"log": arr})
    });
    host.set_assign_slot(2, |ctx, _| {
        let mut arr = ctx["log"].as_array().cloned().unwrap_or_default();
        arr.push(json!("a2"));
        json!({"log": arr})
    });

    let (mut e, _) = new_engine(ir);
    e.start(&host).unwrap();

    // FIRE blocked because r1_armed not active yet.
    let (r, _) = e
        .step(&EngineEvent::external("FIRE", Value::Null), &host)
        .unwrap();
    assert!(r.unhandled);

    // Guard error leaves state & context untouched.
    let err = e
        .step(&EngineEvent::external("MAYBE_FAIL", Value::Null), &host)
        .expect_err("guard error must propagate");
    assert!(err.to_string().contains("boom guard"));
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1_idle", "par.r2.r2_wait"]);
    assert_eq!(e.context()["log"], json!([]));

    // Arm r1 -> FIRE succeeds -> STEP2 composes assign in order.
    e.step(&EngineEvent::external("ARM", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("FIRE", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("STEP2", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.context()["log"], json!(["a1", "a2"]));
    assert_eq!(host.take_log(), vec!["fired_action"]);
}

// ============================================================================
// Stale Delivery, Cancellation, Always Exhaustion, and Concurrency
// ============================================================================

#[test]
fn stale_invoke_and_timer_deliveries_ignored_after_exit_and_reentry() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("working"),
        atomic(
            vec![],
            vec![],
            vec![tr("PAUSE", Some("paused"), false)],
            vec![],
            vec![after_ms(10, vec![outcome("bad", None, vec![])])],
            vec![inv(
                "job",
                vec![outcome("good", None, vec![])],
                vec![outcome("bad", None, vec![])],
            )],
        ),
    );
    states.insert(
        StateId::new("paused"),
        atomic(
            vec![],
            vec![],
            vec![tr("RESUME", Some("working"), false)],
            vec![],
            vec![],
            vec![],
        ),
    );
    states.insert(StateId::new("good"), final_node(None));
    states.insert(StateId::new("bad"), final_node(None));
    let ir = machine("stale", "working", json!({}), states);

    let host = RecordingHost::new();
    let (mut e, clock) = new_engine(ir);
    let (_, fx1) = e.start(&host).unwrap();
    let old_tok = fx1.start_invokes[0].token;
    let owner = fx1.start_invokes[0].owner_node;

    // Pop timer event BEFORE exiting so we can inject it stale after re-entry.
    clock.advance_ms(20.0);
    let stale_timer = e.pop_due_timer(clock.now_ms()).expect("timer due");

    // Exit `working` -> `paused` -> re-enter `working`.
    e.step(&EngineEvent::external("PAUSE", Value::Null), &host)
        .unwrap();
    let (_, fx2) = e
        .step(&EngineEvent::external("RESUME", Value::Null), &host)
        .unwrap();
    let new_tok = fx2.start_invokes[0].token;
    assert_ne!(old_tok, new_tok);

    // Deliver stale DoneActor, ErrorActor, and After timer: all must be ignored.
    let (r_done, _) = e
        .step(
            &EngineEvent::done_actor(owner, 0, "job", json!({})).with_invoke_token(old_tok),
            &host,
        )
        .unwrap();
    assert!(r_done.unhandled);
    let (r_err, _) = e
        .step(
            &EngineEvent::error_actor(owner, 0, "job", "late".into()).with_invoke_token(old_tok),
            &host,
        )
        .unwrap();
    assert!(r_err.unhandled);
    let (r_timer, _) = e.step(&stale_timer, &host).unwrap();
    assert!(r_timer.unhandled);
    assert_eq!(e.active_leaf_rel_ids(), vec!["working"]);

    // Fresh invoke token succeeds normally.
    let (r_ok, _) = e
        .step(
            &EngineEvent::done_actor(owner, 0, "job", json!({})).with_invoke_token(new_tok),
            &host,
        )
        .unwrap();
    assert!(!r_ok.unhandled);
    assert_eq!(e.active_leaf_rel_ids(), vec!["good"]);
    assert_eq!(e.status(), MachineStatus::Done);
}

#[test]
fn delayed_raise_cancelled_by_cancel_action_during_always_chain() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("start"),
        atomic(
            vec![ActionDef::Raise {
                event: "BOOM".into(),
                payload: Value::Null,
                delay: Some(DelayRef::FixedMs(15)),
                id: Some("boom_timer".into()),
            }],
            vec![],
            vec![],
            vec![outcome("canceller", None, vec![])],
            vec![],
            vec![],
        ),
    );
    states.insert(
        StateId::new("canceller"),
        atomic(
            vec![ActionDef::Cancel {
                send_id: "boom_timer".into(),
            }],
            vec![],
            vec![tr("BOOM", Some("failed"), false)],
            vec![],
            vec![],
            vec![],
        ),
    );
    states.insert(StateId::new("failed"), final_node(None));
    let ir = machine("cancel_raise", "start", json!({}), states);

    let host = RecordingHost::new();
    let (mut e, clock) = new_engine(ir);
    e.start(&host).unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["canceller"]);
    clock.advance_ms(100.0);
    assert!(e.pop_due_timer(clock.now_ms()).is_none());
    assert_eq!(e.active_leaf_rel_ids(), vec!["canceller"]);
}

#[tokio::test]
async fn concurrent_actor_send_invoke_subscribe_and_stop_cleans_in_flight() {
    let src = r#"
Ctx = record(ticks = field(int, 0))
S = state_space("working", "paused", "done")
chart = statechart(
    id = "stress_actor",
    initial = S.working,
    context = Ctx(),
    states = {
        S.working: state(
            invoke = invoke(src = "SLOW", on_done = S.done),
            on = [
                transition(
                    event = "TICK",
                    assign = lambda ctx, _ev: update(ctx, ticks = ctx.ticks + 1),
                ),
                transition(event = "PAUSE", target = S.paused),
            ],
        ),
        S.paused: state(
            on = [transition(event = "RESUME", target = S.working)],
        ),
        S.done: final_state(),
    },
)
"#;
    let chart = compile_starlark_str("stress_actor.star", src, None).expect("compile");
    let started = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicBool::new(false));
    let s_clone = Arc::clone(&started);
    let c_clone = Arc::clone(&completed);

    let cb = HostCallbacks::new().on_async_service("SLOW", move |_exec, _ctx, _inp| {
        let s = Arc::clone(&s_clone);
        let c = Arc::clone(&c_clone);
        async move {
            let n = s.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(if n == 0 { 120 } else { 80 })).await;
            c.store(true, Ordering::SeqCst);
            Ok(json!({}))
        }
    });

    let actor = StarnessActor::spawn(&chart, cb).expect("spawn");
    let mut rx = actor.subscribe();

    let obs = tokio::spawn(async move {
        let mut seen = 0usize;
        while seen < 20 && rx.changed().await.is_ok() {
            seen += 1;
        }
        seen
    });

    let mut tasks = Vec::new();
    for i in 0..8 {
        let a = actor.clone();
        tasks.push(tokio::spawn(async move {
            let _ = a.send("TICK").await;
            if i % 2 == 0 {
                let _ = a.send("PAUSE").await;
                let _ = a.send("RESUME").await;
            }
            let mut snap = a.snapshot().await.expect("snapshot");
            if let Some(obj) = snap.context.as_object_mut() {
                obj.insert("ticks".into(), json!(-999));
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }

    let final_snap = actor.snapshot().await.expect("final snapshot");
    assert!(
        final_snap.context["ticks"].as_i64().unwrap_or(-1) >= 0,
        "external snapshot mutation corrupted actor context"
    );

    actor.stop().await;
    let view = actor.subscribe().borrow().clone();
    assert_eq!(view.in_flight_invokes, 0);
    assert_ne!(view.status(), MachineStatus::Running);
    let _ = obs.await;
}

#[test]
fn sync_runner_matches_always_exhaustion_error() {
    let src = r#"
S = state_space("a", "b")
chart = statechart(
    id = "sync_exhaust",
    initial = S.a,
    states = {
        S.a: state(always = S.b),
        S.b: state(always = S.a),
    },
)
"#;
    let chart = compile_starlark_str("sync_exhaust.star", src, None).expect("compile");
    let err = match StarnessSyncRunner::start(&chart, HostCallbacks::new()) {
        Ok(_) => panic!("expected max microsteps error"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("max microsteps"));
}

#[test]
fn entry_and_exit_assign_reducers_execute_in_lca_order_from_starlark() {
    let src = r#"
Ctx = record(log = field(list[str], []))
S = state_space("outer", "a", "b", "outside")

def append_step(label):
    return lambda ctx, _ev: update(ctx, log = ctx.log + [label])

chart = statechart(
    id = "entry_exit_assign",
    initial = S.outer,
    context = Ctx(),
    states = {
        S.outer: compound_state(
            initial = S.a,
            entry = [assign(append_step("enter:outer"))],
            exit = [assign(append_step("exit:outer"))],
            states = {
                S.a: state(
                    entry = [assign(append_step("enter:a"))],
                    exit = [assign(append_step("exit:a"))],
                    on = [
                        transition(
                            event = "TO_B",
                            target = S.b,
                            assign = append_step("tr:a->b"),
                        ),
                    ],
                ),
                S.b: state(
                    entry = [assign(append_step("enter:b"))],
                    exit = [assign(append_step("exit:b"))],
                    on = [
                        transition(
                            event = "LEAVE",
                            target = S.outside,
                            assign = append_step("tr:b->outside"),
                        ),
                    ],
                ),
            },
        ),
        S.outside: final_state(
            entry = [assign(append_step("enter:outside"))],
        ),
    },
)
"#;
    let chart = compile_starlark_str("entry_exit_assign.star", src, None).expect("compile");
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");
    assert_eq!(runner.context()["log"], json!(["enter:outer", "enter:a"]));

    runner.send("TO_B").expect("TO_B");
    assert_eq!(
        runner.context()["log"],
        json!(["enter:outer", "enter:a", "exit:a", "tr:a->b", "enter:b"])
    );

    runner.send("LEAVE").expect("LEAVE");
    assert!(runner.is_done());
    assert_eq!(
        runner.context()["log"],
        json!([
            "enter:outer",
            "enter:a",
            "exit:a",
            "tr:a->b",
            "enter:b",
            "exit:b",
            "exit:outer",
            "tr:b->outside",
            "enter:outside"
        ])
    );
}

#[test]
fn wildcard_and_prefix_event_matching_precedence_ancestor_fallback_and_forbid() {
    let src = r#"
Ctx = record(hits = field(list[str], []))
S = state_space("parent", "child", "locked")

def hit(label):
    return lambda ctx, ev: update(ctx, hits = ctx.hits + [label + ":" + ev["type"]])

chart = statechart(
    id = "wildcard_match",
    initial = S.parent,
    context = Ctx(),
    states = {
        S.parent: compound_state(
            initial = S.child,
            on = [
                transition(event = "*", assign = hit("parent_any")),
                transition(event = "net.*", assign = hit("parent_net")),
                transition(event = "net.http.*", assign = hit("parent_http")),
            ],
            states = {
                S.child: state(
                    on = [
                        transition(event = "net.http.get", assign = hit("child_exact")),
                        transition(event = "LOCK", target = S.locked),
                    ],
                ),
                S.locked: state(
                    on = [
                        forbid(event = "net.*"),
                        transition(event = "net.http.health", assign = hit("locked_exact")),
                    ],
                ),
            },
        ),
    },
)
"#;
    let chart = compile_starlark_str("wildcard_match.star", src, None).expect("compile");
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");

    // Exact match on child beats parent prefix/wildcard.
    runner.send("net.http.get").expect("exact");
    // Longest prefix on parent (`net.http.*`) beats shorter prefix (`net.*`) and `*`.
    runner.send("net.http.post").expect("long prefix");
    // Shorter prefix (`net.*`) beats `*`.
    runner.send("net.tcp.open").expect("short prefix");
    // Catch-all `*` matches unrelated events.
    runner.send("other.event").expect("catch-all");

    assert_eq!(
        runner.context()["hits"],
        json!([
            "child_exact:net.http.get",
            "parent_http:net.http.post",
            "parent_net:net.tcp.open",
            "parent_any:other.event"
        ])
    );

    // Enter locked state where `forbid("net.*")` blocks parent `net.*` / `net.http.*` / `*`,
    // while exact `net.http.health` still wins by specificity!
    runner.send("LOCK").expect("LOCK");
    runner.send("net.http.post").expect("forbidden prefix");
    runner.send("net.http.health").expect("exact beats forbid prefix");
    runner.send("misc.ping").expect("non-net still falls back to parent *");

    assert_eq!(
        runner.context()["hits"],
        json!([
            "child_exact:net.http.get",
            "parent_http:net.http.post",
            "parent_net:net.tcp.open",
            "parent_any:other.event",
            "locked_exact:net.http.health",
            "parent_any:misc.ping"
        ])
    );
}

#[test]
fn multi_target_transition_enters_parallel_regions_atomically_and_rejects_conflicts() {
    let src = r#"
S = state_space("idle", "work", "r1", "a1", "a2", "r2", "b1", "b2", "r3", "c1")
chart = statechart(
    id = "multi_target",
    initial = S.idle,
    states = {
        S.idle: state(
            on = [
                transition(event = "JUMP_BOTH", target = [S.a2, S.b2]),
            ],
        ),
        S.work: parallel_state(
            states = {
                S.r1: compound_state(
                    initial = S.a1,
                    states = {
                        S.a1: state(),
                        S.a2: state(),
                    },
                ),
                S.r2: compound_state(
                    initial = S.b1,
                    states = {
                        S.b1: state(),
                        S.b2: state(),
                    },
                ),
                S.r3: compound_state(
                    initial = S.c1,
                    states = {
                        S.c1: state(),
                    },
                ),
            },
            on = [
                transition(event = "RESET", target = S.idle),
            ],
        ),
    },
)
"#;
    let chart = compile_starlark_str("multi_target.star", src, None).expect("compile");
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");
    assert_eq!(runner.active_states(), vec!["idle"]);

    runner.send("JUMP_BOTH").expect("JUMP_BOTH");
    let active = runner.active_states();
    assert_eq!(active, vec!["work.r1.a2", "work.r2.b2", "work.r3.c1"]);

    // Conflicting sibling targets in a Compound state must be rejected statically.
    let bad_src = r#"
S = state_space("a", "b", "c")
chart = statechart(
    id = "bad_multi",
    initial = S.a,
    states = {
        S.a: state(on = [transition(event = "GO", target = [S.b, S.c])]),
        S.b: state(),
        S.c: state(),
    },
)
"#;
    let err = compile_starlark_str("bad_multi.star", bad_src, None)
        .expect_err("conflicting multi-target should fail static validation");
    assert!(err.to_string().contains("conflicting targets"));
}

#[test]
fn scoped_duplicate_local_state_ids_work_with_history_state_in_on_done_and_rehydrate() {
    let src = r#"
S = state_space("work", "r1", "r2", "idle", "done", "hist", "paused", "finished")
chart = statechart(
    id = "scoped_ids",
    initial = S.work,
    states = {
        S.work: parallel_state(
            states = {
                S.r1: compound_state(
                    initial = S.idle,
                    states = {
                        S.idle: state(
                            on = [transition(event = "R1_DONE", target = S.done)],
                        ),
                        S.done: final_state(),
                        S.hist: shallow_history(target = S.idle),
                    },
                ),
                S.r2: compound_state(
                    initial = S.idle,
                    states = {
                        S.idle: state(
                            on = [
                                transition(
                                    event = "R2_DONE",
                                    target = S.done,
                                    guard = state_in(state_id("work.r1.done")),
                                ),
                            ],
                        ),
                        S.done: final_state(),
                    },
                ),
            },
            on = [
                transition(event = "PAUSE", target = S.paused),
            ],
            on_done = S.finished,
        ),
        S.paused: state(
            on = [
                transition(event = "RESUME_R1_HIST", target = state_id("work.r1.hist")),
            ],
        ),
        S.finished: final_state(),
    },
)
"#;
    let chart = compile_starlark_str("scoped_ids.star", src, None).expect("compile");
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");
    assert_eq!(runner.active_states(), vec!["work.r1.idle", "work.r2.idle"]);

    // R2_DONE guarded on `work.r1.done` should NOT fire yet.
    runner.send("R2_DONE").expect("R2_DONE blocked");
    assert_eq!(runner.active_states(), vec!["work.r1.idle", "work.r2.idle"]);

    // Complete r1 -> work.r1.done.
    runner.send("R1_DONE").expect("R1_DONE");
    assert_eq!(runner.active_states(), vec!["work.r1.done", "work.r2.idle"]);

    // Pause, snapshot, rehydrate into fresh Engine, resume via `work.r1.hist`!
    runner.send("PAUSE").expect("PAUSE");
    assert_eq!(runner.active_states(), vec!["paused"]);
    let snap = runner.snapshot();

    let graph = Arc::new(IrGraph::from_ir(&chart.ir));
    let mut engine = Engine::new(graph, Arc::new(SimulatedClock::new()));
    let host = starness_runtime::engine::ChartEngineHost::new(
        Arc::new(chart.clone()),
        HostCallbacks::new(),
        None,
        0,
    );
    engine.rehydrate(&snap, &host).expect("rehydrate");
    engine
        .step(&EngineEvent::external("RESUME_R1_HIST", json!({})), &host)
        .expect("resume");
    assert_eq!(engine.active_leaf_rel_ids(), vec!["work.r1.done", "work.r2.idle"]);

    // Now R2_DONE guard passes and parallel `on_done` transitions to `finished`.
    engine
        .step(&EngineEvent::external("R2_DONE", json!({})), &host)
        .expect("R2_DONE");
    assert!(engine.is_done());
    assert_eq!(engine.active_leaf_rel_ids(), vec!["finished"]);
}

#[tokio::test]
async fn live_bidirectional_send_to_parent_child_and_auto_forward_end_to_end() {
    let child_src = r#"
ChildCtx = record(pings = field(int, 0), forwarded = field(int, 0))
S = state_space("listening", "done")
chart = statechart(
    id = "ping_child",
    initial = S.listening,
    context = ChildCtx(),
    states = {
        S.listening: state(
            on = [
                transition(
                    event = "PING",
                    assign = lambda ctx, _ev: update(ctx, pings = ctx.pings + 1),
                    actions = [send_parent(event = "PONG", payload = {"from": "child"})],
                ),
                transition(
                    event = "BROADCAST",
                    assign = lambda ctx, _ev: update(ctx, forwarded = ctx.forwarded + 1),
                    actions = [send_parent(event = "GOT_BROADCAST")],
                ),
                transition(event = "FINISH", target = S.done),
            ],
        ),
        S.done: final_state(output = lambda ctx: {"pings": ctx.pings, "forwarded": ctx.forwarded}),
    },
)
"#;
    let parent_src = r#"
load("child.star", child_chart = "chart")
ParentCtx = record(pongs = field(int, 0), broadcasts = field(int, 0), child_out = field(dict, {}))
S = state_space("active", "done")
chart = statechart(
    id = "ping_parent",
    initial = S.active,
    context = ParentCtx(),
    states = {
        S.active: state(
            invoke = invoke_statechart(
                id = "worker",
                chart = child_chart,
                auto_forward = True,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, child_out = ev["output"]["output"]),
                ),
            ),
            on = [
                transition(
                    event = "SEND_PING",
                    actions = [send_to(to = "worker", event = "PING")],
                ),
                transition(
                    event = "PONG",
                    assign = lambda ctx, _ev: update(ctx, pongs = ctx.pongs + 1),
                ),
                transition(
                    event = "GOT_BROADCAST",
                    assign = lambda ctx, _ev: update(ctx, broadcasts = ctx.broadcasts + 1),
                ),
                transition(
                    event = "STOP_CHILD",
                    actions = [send_to(to = "worker", event = "FINISH")],
                ),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
    let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([(
        "child.star".to_owned(),
        child_src.to_owned(),
    )]));
    let compiled =
        starness_starlark::compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("compile");

    let actor = StarnessActor::spawn_with_builtins(&compiled).expect("spawn");
    // Give the invoked child actor a moment to register its mailbox.
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Parent -> Child via SendTo::Child, Child -> Parent via SendTo::Parent.
    actor.send("SEND_PING").await.expect("SEND_PING");
    // External event on parent is auto-forwarded to child because auto_forward = True.
    actor.send("BROADCAST").await.expect("BROADCAST");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ctx = actor.context().await.unwrap();
            if ctx["pongs"].as_i64() == Some(1) && ctx["broadcasts"].as_i64() == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("parent should receive PONG and GOT_BROADCAST from child");

    actor.send("STOP_CHILD").await.expect("STOP_CHILD");
    tokio::time::timeout(Duration::from_secs(2), actor.wait_done())
        .await
        .expect("parent should finish when child finishes")
        .expect("wait_done");

    assert!(actor.is_in("done"));
    let ctx = actor.context().await.unwrap();
    assert_eq!(ctx["child_out"], json!({"pings": 1, "forwarded": 1}));
}

#[tokio::test]
async fn dynamic_spawn_child_survives_state_exit_supports_messaging_and_stop_child() {
    let worker_src = r#"
WorkerCtx = record(count = field(int, 0))
S = state_space("running", "done")
chart = statechart(
    id = "dyn_worker",
    initial = S.running,
    context = WorkerCtx(),
    states = {
        S.running: state(
            on = [
                transition(
                    event = "WORK",
                    assign = lambda ctx, _ev: update(ctx, count = ctx.count + 1),
                    actions = [send_parent(event = "WORKER_ACK")],
                ),
                transition(event = "COMPLETE", target = S.done),
            ],
        ),
        S.done: final_state(output = lambda ctx: {"count": ctx.count}),
    },
)
"#;
    let parent_src = r#"
load("worker.star", worker_chart = "chart")
ParentCtx = record(acks = field(int, 0), done_seen = field(bool, False))
S = state_space("boot", "working", "stopped", "done")
chart = statechart(
    id = "dyn_parent",
    initial = S.boot,
    context = ParentCtx(),
    states = {
        S.boot: state(
            entry = [spawn_child(id = "bg", chart = worker_chart, auto_forward = False)],
            on = [transition(event = "ENTER_WORKING", target = S.working)],
        ),
        S.working: state(
            on = [
                transition(
                    event = "POKE",
                    actions = [send_to(to = "bg", event = "WORK")],
                ),
                transition(
                    event = "WORKER_ACK",
                    assign = lambda ctx, _ev: update(ctx, acks = ctx.acks + 1),
                ),
                transition(
                    event = "KILL_BG",
                    target = S.stopped,
                    actions = [stop_child(id = "bg")],
                ),
                transition(
                    event = "FINISH_BG",
                    actions = [send_to(to = "bg", event = "COMPLETE")],
                ),
                transition(
                    event = "starness.done.actor.bg",
                    target = S.done,
                    assign = lambda ctx, _ev: update(ctx, done_seen = True),
                ),
            ],
        ),
        S.stopped: final_state(),
        S.done: final_state(),
    },
)
"#;
    let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([(
        "worker.star".to_owned(),
        worker_src.to_owned(),
    )]));
    let compiled =
        starness_starlark::compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("compile");

    // Run 1: spawn in `boot`, transition to `working` (child survives state exit!), poke, finish -> starness.done.actor.bg.
    let actor = StarnessActor::spawn_with_builtins(&compiled).expect("spawn");
    tokio::time::sleep(Duration::from_millis(30)).await;
    actor.send("ENTER_WORKING").await.expect("ENTER_WORKING");
    actor.send("POKE").await.expect("POKE");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if actor.context().await.unwrap()["acks"].as_i64() == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("spawned child should survive state exit and reply to parent");

    actor.send("FINISH_BG").await.expect("FINISH_BG");
    tokio::time::timeout(Duration::from_secs(2), actor.wait_done())
        .await
        .expect("parent should receive starness.done.actor.bg")
        .expect("wait_done");
    assert!(actor.is_in("done"));
    assert_eq!(actor.context().await.unwrap()["done_seen"], json!(true));

    // Run 2: explicit `stop_child` cleans up in-flight spawned child cleanly.
    let actor2 = StarnessActor::spawn_with_builtins(&compiled).expect("spawn2");
    tokio::time::sleep(Duration::from_millis(30)).await;
    actor2.send("ENTER_WORKING").await.expect("ENTER_WORKING");
    actor2.send("KILL_BG").await.expect("KILL_BG");
    tokio::time::timeout(Duration::from_secs(2), actor2.wait_done())
        .await
        .expect("actor2 should finish in stopped")
        .expect("wait_done");
    assert!(actor2.is_in("stopped"));
    assert_eq!(actor2.subscribe().borrow().in_flight_invokes, 0);

    // Run 3: parent `stop()` cleans up spawned child without leaking.
    let actor3 = StarnessActor::spawn_with_builtins(&compiled).expect("spawn3");
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(actor3.subscribe().borrow().in_flight_invokes, 1);
    actor3.stop().await;
    assert_eq!(actor3.subscribe().borrow().in_flight_invokes, 0);
}

#[tokio::test]
async fn dynamic_spawn_child_auto_forward_bidirectional_send_and_parent_stop_cascade() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    let worker_src = r#"
WorkerCtx = record(pokes = field(int, 0), broadcasts = field(int, 0))
S = state_space("running", "hanging", "done")
chart = statechart(
    id = "af_worker",
    initial = S.running,
    context = WorkerCtx(),
    states = {
        S.running: state(
            on = [
                transition(
                    event = "POKE",
                    assign = lambda ctx, _ev: update(ctx, pokes = ctx.pokes + 1),
                    actions = [send_parent(event = "CHILD_PONG")],
                ),
                transition(
                    event = "BROADCAST",
                    assign = lambda ctx, _ev: update(ctx, broadcasts = ctx.broadcasts + 1),
                    actions = [send_parent(event = "CHILD_BC")],
                ),
                transition(event = "HANG", target = S.hanging),
                transition(event = "STOP", target = S.done),
            ],
        ),
        S.hanging: state(
            invoke = invoke(src = "BLOCK_CHILD", input = {}, on_done = S.done),
        ),
        S.done: final_state(output = lambda ctx: {"pokes": ctx.pokes, "broadcasts": ctx.broadcasts}),
    },
)
"#;
    let parent_src = r#"
load("worker.star", worker_chart = "chart")
ParentCtx = record(pongs = field(int, 0), bcs = field(int, 0))
S = state_space("active", "done")
chart = statechart(
    id = "af_parent",
    initial = S.active,
    context = ParentCtx(),
    states = {
        S.active: state(
            entry = [spawn_child(id = "bg", chart = worker_chart, auto_forward = True)],
            on = [
                transition(event = "PING_BG", actions = [send_to(to = "bg", event = "POKE")]),
                transition(
                    event = "CHILD_PONG",
                    assign = lambda ctx, _ev: update(ctx, pongs = ctx.pongs + 1),
                ),
                transition(
                    event = "CHILD_BC",
                    assign = lambda ctx, _ev: update(ctx, bcs = ctx.bcs + 1),
                ),
                transition(event = "HANG_BG", actions = [send_to(to = "bg", event = "HANG")]),
                transition(event = "starness.done.actor.bg", target = S.done),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
    let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([(
        "worker.star".to_owned(),
        worker_src.to_owned(),
    )]));
    let compiled =
        starness_starlark::compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("compile af_parent");

    let block_started = Arc::new(Notify::new());
    let block_dropped = Arc::new(AtomicBool::new(false));
    let bs = Arc::clone(&block_started);
    let bd = Arc::clone(&block_dropped);
    let cbs = HostCallbacks::with_builtins().on_async_service("BLOCK_CHILD", move |_exec, _ctx, _inp| {
        let bs = Arc::clone(&bs);
        let bd = Arc::clone(&bd);
        async move {
            struct Guard(Arc<AtomicBool>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _g = Guard(bd);
            bs.notify_one();
            std::future::pending::<anyhow::Result<Value>>().await
        }
    });

    let actor = StarnessActor::spawn(&compiled, cbs).expect("spawn af_parent");
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Direct parent -> child -> parent roundtrip AND auto_forward broadcast.
    actor.send("PING_BG").await.expect("PING_BG");
    actor.send("BROADCAST").await.expect("BROADCAST");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ctx = actor.context().await.unwrap();
            if ctx["pongs"] == 1 && ctx["bcs"] == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bidirectional send_to + auto_forward must deliver both replies");

    // Put spawned child into a blocking invoke, then stop parent -> must cascade synchronously.
    actor.send("HANG_BG").await.expect("HANG_BG");
    tokio::time::timeout(Duration::from_secs(2), block_started.notified())
        .await
        .expect("BLOCK_CHILD should start");
    actor.stop().await;
    assert!(
        block_dropped.load(Ordering::SeqCst),
        "stopping parent must cascade cancellation to dynamically spawned child invoke"
    );
    assert_eq!(actor.subscribe().borrow().in_flight_invokes, 0);
}

#[test]
fn deeply_nested_parallel_compound_parallel_lca_multi_target_and_history() {
    let src = r#"
Ctx = record(log = field(list[str], []))
S = state_space(
    "outer",
    "left",
    "right",
    "box",
    "inner",
    "rx",
    "ry",
    "x1",
    "x2",
    "y1",
    "y2",
    "box_hist",
    "aux_a",
    "aux_b",
    "outside",
)
chart = statechart(
    id = "deep_lca",
    context = Ctx(),
    initial = S.outer,
    states = {
        S.outer: parallel_state(
            states = {
                S.left: compound_state(
                    initial = S.box,
                    states = {
                        S.box: compound_state(
                            initial = S.inner,
                            entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+box"]))],
                            exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-box"]))],
                            states = {
                                S.box_hist: deep_history(target = S.inner),
                                S.inner: parallel_state(
                                    entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+inner"]))],
                                    exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-inner"]))],
                                    states = {
                                        S.rx: compound_state(
                                            initial = S.x1,
                                            states = {
                                                S.x1: state(
                                                    entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+x1"]))],
                                                    exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-x1"]))],
                                                ),
                                                S.x2: state(
                                                    entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+x2"]))],
                                                    exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-x2"]))],
                                                ),
                                            },
                                        ),
                                        S.ry: compound_state(
                                            initial = S.y1,
                                            states = {
                                                S.y1: state(
                                                    entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+y1"]))],
                                                    exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-y1"]))],
                                                ),
                                                S.y2: state(
                                                    entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+y2"]))],
                                                    exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-y2"]))],
                                                ),
                                            },
                                        ),
                                    },
                                ),
                            },
                            on = [
                                transition(event = "JUMP_XY", target = [S.x2, S.y2]),
                                transition(event = "LEAVE", target = S.outside),
                            ],
                        ),
                    },
                ),
                S.right: compound_state(
                    initial = S.aux_a,
                    states = {
                        S.aux_a: state(
                            entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+aux_a"]))],
                            exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-aux_a"]))],
                            on = [transition(event = "FLIP_AUX", target = S.aux_b)],
                        ),
                        S.aux_b: state(
                            entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+aux_b"]))],
                            exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-aux_b"]))],
                        ),
                    },
                ),
            },
        ),
        S.outside: state(
            entry = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["+outside"]))],
            exit = [assign(lambda ctx, _ev: update(ctx, log = ctx.log + ["-outside"]))],
            on = [transition(event = "RESTORE", target = S.box_hist)],
        ),
    },
)
"#;
    let compiled = starness_starlark::compile_starlark_str("deep_lca.star", src, Some("chart"))
        .expect("compile deep_lca");
    let mut runner = StarnessSyncRunner::start(&compiled, HostCallbacks::default()).expect("start");
    assert!(runner.is_in("x1") && runner.is_in("y1") && runner.is_in("aux_a"));

    // Multi-target transition into orthogonal regions inside inner parallel.
    runner.send("JUMP_XY").expect("JUMP_XY");
    assert!(runner.is_in("x2") && runner.is_in("y2") && runner.is_in("aux_a"));

    // Sibling region transition does not disturb inner parallel.
    runner.send("FLIP_AUX").expect("FLIP_AUX");
    assert!(runner.is_in("x2") && runner.is_in("y2") && runner.is_in("aux_b"));

    // Exit entire outer parallel -> LCA exits children before parents.
    let pre_leave_len = runner.context()["log"].as_array().unwrap().len();
    runner.send("LEAVE").expect("LEAVE");
    assert!(runner.is_in("outside"));
    let leave_slice: Vec<String> = runner.context()["log"].as_array().unwrap()[pre_leave_len..]
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    let idx_x2 = leave_slice.iter().position(|s| s == "-x2").expect("-x2");
    let idx_y2 = leave_slice.iter().position(|s| s == "-y2").expect("-y2");
    let idx_inner = leave_slice.iter().position(|s| s == "-inner").expect("-inner");
    let idx_box = leave_slice.iter().position(|s| s == "-box").expect("-box");
    let idx_out = leave_slice.iter().position(|s| s == "+outside").expect("+outside");
    assert!(idx_x2 < idx_inner && idx_y2 < idx_inner, "leaf exits before inner: {leave_slice:?}");
    assert!(idx_inner < idx_box, "inner exits before box: {leave_slice:?}");
    assert!(idx_box < idx_out, "box exits before entering outside: {leave_slice:?}");

    // Deep history restore across nested outer parallel -> box -> inner parallel -> (x2, y2).
    runner.send("RESTORE").expect("RESTORE");
    assert!(
        runner.is_in("x2") && runner.is_in("y2"),
        "deep history must restore both orthogonal regions x2 & y2; active={:?}",
        runner.active_states()
    );
}
