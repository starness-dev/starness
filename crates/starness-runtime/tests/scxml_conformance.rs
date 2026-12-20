//! W3C SCXML Core Conformance Suite + Starlark-to-Engine Integration Tests.
//!
//! Covers:
//! - Internal (`raise`) vs. external event queue priority across macrosteps (test144/150/401/402)
//! - Conflict preemption & document-order tie-breaking (test403/404/405/406)
//! - `StateIn` guard timing during exit/transition/entry phases (test354/409/412)
//! - Compound internal self-transition vs. external (`reenter`) vs. targetless (test403c/504/505)
//! - Nested `Parallel`, `History` inside `Parallel`, `History` -> `History`, cross-boundary `History` (test387/579/580)
//! - One-shot `on_done` semantics, `FinalOutput` (`Static` & `DynamicSlot`) payload, nested cascades (test372/416/417/422)
//! - `SendTo` (`Parent`/`SelfActor`/`Child`), `Emit` (static & dynamic), `Log`, dynamic `after`, `TraceRecord` ordering
//! - End-to-end compiled `.star` + `ChartEngineHost` integration

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use serde_json::{Value, json};
use starness_ir::{
    ActionDef, ActiveStateBody, AfterDef, AssignRef, CallableId, DelayRef, EmitPayload,
    FinalOutput, GuardRef, MachineDef, MachineSchema, MachineSpans, OutcomeDef, SendTarget,
    StateId, StateKind, StateNodeDef, TransitionDef, TransitionKind,
};
use starness_runtime::engine::{
    Engine, EngineClock, EngineEvent, EngineHost, IrGraph, MachineStatus, SimulatedClock,
};
use starness_runtime::{ChartRuntimeError, HostCallbacks, StarnessSyncRunner, TraceEvent};
use starness_starlark::compile_starlark_str;

fn assert_valid_configuration(engine: &Engine) {
    let graph = engine.graph();
    let active: HashSet<_> = engine.active_configuration().into_iter().collect();
    assert!(!active.is_empty(), "active configuration must never be empty");

    for &nid in &active {
        let node = graph.node(nid);
        assert!(
            !node.is_history,
            "history pseudo-state `{}` must never stay active",
            node.dotted_rel
        );
        let mut cur = node.parent;
        while let Some(p) = cur {
            assert!(
                active.contains(&p),
                "node `{}` missing active ancestor `{}`",
                node.dotted_rel,
                graph.node(p).dotted_rel
            );
            cur = graph.node(p).parent;
        }
    }

    let root_active = graph
        .root_children
        .iter()
        .filter(|c| active.contains(c))
        .count();
    assert_eq!(root_active, 1, "root must have exactly 1 active child");

    for &nid in &active {
        let node = graph.node(nid);
        if node.is_compound {
            let count = node
                .children
                .iter()
                .filter(|c| active.contains(c))
                .count();
            assert_eq!(
                count, 1,
                "compound `{}` must have exactly 1 active child, got {count}",
                node.dotted_rel
            );
        } else if node.is_parallel {
            for &region in &node.children {
                if graph.node(region).is_history {
                    continue;
                }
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

type AssignFn = Box<dyn Fn(&Value, &EngineEvent) -> Result<Value, ChartRuntimeError> + Send + Sync>;
type GuardFn = Box<dyn Fn(&Value, &EngineEvent) -> Result<bool, ChartRuntimeError> + Send + Sync>;
type ActionFn =
    Box<dyn Fn(&mut Value, &EngineEvent) -> Result<(), ChartRuntimeError> + Send + Sync>;
type EmitFn = Box<dyn Fn(&Value, &EngineEvent) -> Result<Value, ChartRuntimeError> + Send + Sync>;
type DelayFn = Box<dyn Fn(&Value, &EngineEvent) -> Result<f64, ChartRuntimeError> + Send + Sync>;
type FinalFn = Box<dyn Fn(&Value) -> Value + Send + Sync>;

struct ScxmlHost {
    log: Mutex<Vec<String>>,
    guards: Mutex<HashMap<String, GuardFn>>,
    actions: Mutex<HashMap<String, ActionFn>>,
    assign_slots: Mutex<HashMap<usize, AssignFn>>,
    emit_slots: Mutex<HashMap<usize, EmitFn>>,
    delay_named: Mutex<HashMap<String, DelayFn>>,
    delay_slots: Mutex<HashMap<usize, DelayFn>>,
    final_slots: Mutex<HashMap<usize, FinalFn>>,
    emitted: Mutex<Vec<(String, Value)>>,
    sent: Mutex<Vec<(SendTarget, String, Value)>>,
}

impl ScxmlHost {
    fn new() -> Self {
        Self {
            log: Mutex::new(Vec::new()),
            guards: Mutex::new(HashMap::new()),
            actions: Mutex::new(HashMap::new()),
            assign_slots: Mutex::new(HashMap::new()),
            emit_slots: Mutex::new(HashMap::new()),
            delay_named: Mutex::new(HashMap::new()),
            delay_slots: Mutex::new(HashMap::new()),
            final_slots: Mutex::new(HashMap::new()),
            emitted: Mutex::new(Vec::new()),
            sent: Mutex::new(Vec::new()),
        }
    }

    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    fn take_emitted(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.emitted.lock().unwrap())
    }

    fn take_sent(&self) -> Vec<(SendTarget, String, Value)> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }

    fn set_guard<F>(&self, name: &str, f: F)
    where
        F: Fn(&Value, &EngineEvent) -> Result<bool, ChartRuntimeError> + Send + Sync + 'static,
    {
        self.guards
            .lock()
            .unwrap()
            .insert(name.to_owned(), Box::new(f));
    }

    fn set_action<F>(&self, name: &str, f: F)
    where
        F: Fn(&mut Value, &EngineEvent) -> Result<(), ChartRuntimeError> + Send + Sync + 'static,
    {
        self.actions
            .lock()
            .unwrap()
            .insert(name.to_owned(), Box::new(f));
    }

    fn set_assign<F>(&self, slot: usize, f: F)
    where
        F: Fn(&Value, &EngineEvent) -> Result<Value, ChartRuntimeError> + Send + Sync + 'static,
    {
        self.assign_slots.lock().unwrap().insert(slot, Box::new(f));
    }

    fn set_emit_slot<F>(&self, slot: usize, f: F)
    where
        F: Fn(&Value, &EngineEvent) -> Result<Value, ChartRuntimeError> + Send + Sync + 'static,
    {
        self.emit_slots.lock().unwrap().insert(slot, Box::new(f));
    }

    fn set_delay_named<F>(&self, name: &str, f: F)
    where
        F: Fn(&Value, &EngineEvent) -> Result<f64, ChartRuntimeError> + Send + Sync + 'static,
    {
        self.delay_named
            .lock()
            .unwrap()
            .insert(name.to_owned(), Box::new(f));
    }

    fn set_delay_slot<F>(&self, slot: usize, f: F)
    where
        F: Fn(&Value, &EngineEvent) -> Result<f64, ChartRuntimeError> + Send + Sync + 'static,
    {
        self.delay_slots.lock().unwrap().insert(slot, Box::new(f));
    }

    fn set_final_slot<F>(&self, slot: usize, f: F)
    where
        F: Fn(&Value) -> Value + Send + Sync + 'static,
    {
        self.final_slots.lock().unwrap().insert(slot, Box::new(f));
    }
}

impl EngineHost for ScxmlHost {
    fn eval_guard_named(
        &self,
        name: &str,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError> {
        let map = self.guards.lock().unwrap();
        match map.get(name) {
            Some(f) => f(ctx, event),
            None => Ok(true),
        }
    }

    fn eval_guard_slot(
        &self,
        _slot: CallableId,
        _ctx: &Value,
        _event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError> {
        Ok(true)
    }

    fn eval_assign_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError> {
        let map = self.assign_slots.lock().unwrap();
        match map.get(&slot.0) {
            Some(f) => f(ctx, event),
            None => Ok(ctx.clone()),
        }
    }

    fn eval_action_named(
        &self,
        name: &str,
        ctx: &mut Value,
        event: &EngineEvent,
    ) -> Result<(), ChartRuntimeError> {
        self.log.lock().unwrap().push(name.to_owned());
        let map = self.actions.lock().unwrap();
        if let Some(f) = map.get(name) {
            f(ctx, event)?;
        }
        Ok(())
    }

    fn eval_emit_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError> {
        let map = self.emit_slots.lock().unwrap();
        match map.get(&slot.0) {
            Some(f) => f(ctx, event),
            None => Ok(Value::Null),
        }
    }

    fn eval_delay_named(
        &self,
        name: &str,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError> {
        let map = self.delay_named.lock().unwrap();
        match map.get(name) {
            Some(f) => f(ctx, event),
            None => Ok(10.0),
        }
    }

    fn eval_delay_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError> {
        let map = self.delay_slots.lock().unwrap();
        match map.get(&slot.0) {
            Some(f) => f(ctx, event),
            None => Ok(10.0),
        }
    }

    fn eval_final_output_slot(
        &self,
        _state_key: &str,
        slot: CallableId,
        ctx: &Value,
    ) -> Result<Value, ChartRuntimeError> {
        let map = self.final_slots.lock().unwrap();
        match map.get(&slot.0) {
            Some(f) => Ok(f(ctx)),
            None => Ok(Value::Null),
        }
    }

    fn on_emitted(&self, event: &str, payload: &Value) {
        self.emitted
            .lock()
            .unwrap()
            .push((event.to_owned(), payload.clone()));
    }

    fn on_send_to(&self, target: &SendTarget, event: &str, payload: &Value) {
        self.sent
            .lock()
            .unwrap()
            .push((target.clone(), event.to_owned(), payload.clone()));
    }
}

fn node(kind: StateKind) -> StateNodeDef {
    StateNodeDef {
        kind,
        tags: vec![],
        meta: None,
        description: None,
        span: None,
    }
}

fn atomic(body: ActiveStateBody) -> StateNodeDef {
    node(StateKind::Atomic(body))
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

fn final_state(output: Option<FinalOutput>) -> StateNodeDef {
    node(StateKind::Final {
        entry: vec![],
        exit: vec![],
        output,
    })
}

fn history(deep: bool, default_target: Option<&str>) -> StateNodeDef {
    node(StateKind::History {
        deep,
        default_target: default_target.map(StateId::new),
    })
}

fn tr(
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

fn outcome(
    target: Option<&str>,
    guard: Option<GuardRef>,
    assign: Option<AssignRef>,
    actions: Vec<ActionDef>,
) -> OutcomeDef {
    OutcomeDef {
        targets: target.map(StateId::new).into_iter().collect(),
        guard,
        actions,
        assign,
        reenter: false,
        description: None,
        span: None,
    }
}

fn named(name: &str) -> ActionDef {
    ActionDef::Named(name.to_owned())
}

fn raise(event: &str, payload: Value) -> ActionDef {
    ActionDef::Raise {
        event: event.to_owned(),
        payload,
        delay: None,
        id: None,
    }
}

fn machine(
    id: &str,
    initial: &str,
    context: Value,
    states: IndexMap<StateId, StateNodeDef>,
) -> MachineDef {
    MachineDef {
        id: id.to_owned(),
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

fn new_engine(ir: MachineDef) -> (Engine, Arc<SimulatedClock>) {
    let clock = Arc::new(SimulatedClock::new());
    let graph = Arc::new(IrGraph::from_ir(&ir));
    (Engine::new(graph, clock.clone()), clock)
}

// ============================================================================
// Group 1: Internal (`raise`) vs. External Event Queue Priority
// (W3C test144, test150, test401, test402)
// ============================================================================

#[test]
fn scxml_test144_internal_raise_processed_before_next_external_event() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            entry: vec![raise("INT", Value::Null), named("enter_s0")],
            on: vec![
                tr("INT", Some("s1"), None, None, vec![named("on_int")], false),
                tr("EXT", Some("fail"), None, None, vec![], false),
            ],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s1"),
        atomic(ActiveStateBody {
            on: vec![tr("EXT", Some("pass"), None, None, vec![named("on_ext")], false)],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("pass"), final_state(None));
    states.insert(StateId::new("fail"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t144", "s0", json!({}), states));
    e.start(&host).unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["s1"]);
    assert_eq!(host.take_log(), vec!["enter_s0", "on_int"]);

    e.step(&EngineEvent::external("EXT", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
    assert_eq!(host.take_log(), vec!["on_ext"]);
}

#[test]
fn scxml_test150_multiple_raised_events_fifo_order() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            entry: vec![raise("E1", Value::Null), raise("E2", Value::Null)],
            on: vec![
                tr("E1", Some("s1"), None, None, vec![named("got_e1")], false),
                tr("E2", Some("fail"), None, None, vec![], false),
            ],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s1"),
        atomic(ActiveStateBody {
            on: vec![tr("E2", Some("pass"), None, None, vec![named("got_e2")], false)],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("pass"), final_state(None));
    states.insert(StateId::new("fail"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t150", "s0", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
    assert_eq!(host.take_log(), vec!["got_e1", "got_e2"]);
}

#[test]
fn scxml_test401_raise_in_entry_chains_across_microsteps_before_external() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            on: vec![tr("GO", Some("s1"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s1"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_s1"), raise("STEP2", Value::Null)],
            on: vec![tr("STEP2", Some("s2"), None, None, vec![named("tr_s2")], false)],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s2"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_s2"), raise("STEP3", Value::Null)],
            on: vec![tr("STEP3", Some("pass"), None, None, vec![named("tr_pass")], false)],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("pass"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t401", "s0", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("GO", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
    assert_eq!(
        host.take_log(),
        vec!["enter_s1", "tr_s2", "enter_s2", "tr_pass"]
    );
}

#[test]
fn scxml_test402_raise_in_exit_and_transition_actions_fifo() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            exit: vec![named("exit_s0"), raise("FROM_EXIT", Value::Null)],
            on: vec![tr(
                "GO",
                Some("s1"),
                None,
                None,
                vec![named("on_go"), raise("FROM_TR", Value::Null)],
                false,
            )],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s1"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_s1")],
            on: vec![
                tr("FROM_EXIT", Some("s2"), None, None, vec![named("got_exit")], false),
                tr("FROM_TR", Some("fail"), None, None, vec![], false),
            ],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s2"),
        atomic(ActiveStateBody {
            on: vec![tr("FROM_TR", Some("pass"), None, None, vec![named("got_tr")], false)],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("pass"), final_state(None));
    states.insert(StateId::new("fail"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t402", "s0", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("GO", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
    assert_eq!(
        host.take_log(),
        vec!["exit_s0", "on_go", "enter_s1", "got_exit", "got_tr"]
    );
}

#[test]
fn scxml_always_runs_before_internal_raise_queue() {
    // W3C SCXML Appendix D: eventless (`always`) transitions have priority over internal queue.
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            entry: vec![raise("E1", Value::Null), named("enter_s0")],
            always: vec![outcome(Some("s1"), None, None, vec![named("always_to_s1")])],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s1"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_s1")],
            on: vec![tr("E1", Some("pass"), None, None, vec![named("s1_got_e1")], false)],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("pass"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("always_before_raise", "s0", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
    assert_eq!(
        host.take_log(),
        vec!["enter_s0", "always_to_s1", "enter_s1", "s1_got_e1"]
    );
}

#[test]
fn scxml_raise_with_payload_delivered_to_guard_and_action() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            entry: vec![raise("DATA", json!({"n": 7}))],
            on: vec![tr(
                "DATA",
                Some("pass"),
                Some(GuardRef::Named("is_seven".into())),
                None,
                vec![named("capture")],
                false,
            )],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("pass"), final_state(None));

    let host = ScxmlHost::new();
    host.set_guard("is_seven", |_ctx, ev| Ok(ev.payload()["n"] == json!(7)));
    host.set_action("capture", |ctx, ev| {
        ctx["captured"] = ev.payload()["n"].clone();
        Ok(())
    });

    let (mut e, _) = new_engine(machine("raise_payload", "s0", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
    assert_eq!(e.context()["captured"], json!(7));
}

// ============================================================================
// Group 2: Conflict Preemption & Document-Order Tie-Breaking
// (W3C test403, test404, test405, test406)
// ============================================================================

#[test]
fn scxml_test403a_targetless_descendant_in_r2_preempts_targeted_ancestor_via_r1() {
    // r1 has no handler for E -> bubbles to `par` (targeted -> `outside`).
    // r2 has a targetless handler for E -> MUST preempt `par`'s targeted transition!
    let mut r1_states = IndexMap::new();
    r1_states.insert(StateId::new("r1a"), atomic(ActiveStateBody::default()));
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", None, None, None, vec![named("r2_targetless")], false)],
            ..Default::default()
        }),
    );
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            ActiveStateBody {
                exit: vec![named("exit_par")],
                on: vec![tr("E", Some("outside"), None, None, vec![named("par_exit_tr")], false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(StateId::new("outside"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t403a", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("E", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1a", "par.r2.r2a"]);
    assert_eq!(host.take_log(), vec!["r2_targetless"]);
}

#[test]
fn scxml_test403b_targetless_descendant_in_r1_rejects_targeted_ancestor_via_r2() {
    // Symmetric order: r1 has targetless handler, r2 bubbles to `par` (targeted).
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", None, None, None, vec![named("r1_targetless")], false)],
            ..Default::default()
        }),
    );
    let mut r2_states = IndexMap::new();
    r2_states.insert(StateId::new("r2a"), atomic(ActiveStateBody::default()));
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            ActiveStateBody {
                on: vec![tr("E", Some("outside"), None, None, vec![named("par_tr")], false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(StateId::new("outside"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t403b", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("E", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1a", "par.r2.r2a"]);
    assert_eq!(host.take_log(), vec!["r1_targetless"]);
}

#[test]
fn scxml_test403c_targeted_descendant_preempts_targeted_ancestor_in_parallel() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(StateId::new("r1a"), atomic(ActiveStateBody::default()));
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", Some("r2b"), None, None, vec![named("r2_step")], false)],
            ..Default::default()
        }),
    );
    r2_states.insert(StateId::new("r2b"), atomic(ActiveStateBody::default()));
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            ActiveStateBody {
                on: vec![tr("E", Some("outside"), None, None, vec![named("par_tr")], false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(StateId::new("outside"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t403c", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("E", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1a", "par.r2.r2b"]);
    assert_eq!(host.take_log(), vec!["r2_step"]);
}

#[test]
fn scxml_test404_document_order_tie_breaking_across_orthogonal_regions() {
    // Both r1 and r2 exit `par` on E -> exit sets intersect -> first in document order (r1) wins.
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", Some("from_r1"), None, None, vec![named("r1_wins")], false)],
            ..Default::default()
        }),
    );
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", Some("from_r2"), None, None, vec![named("r2_loses")], false)],
            ..Default::default()
        }),
    );
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(regions, Default::default(), vec![]),
    );
    states.insert(StateId::new("from_r1"), final_state(None));
    states.insert(StateId::new("from_r2"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t404", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("E", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["from_r1"]);
    assert_eq!(host.take_log(), vec!["r1_wins"]);
}

#[test]
fn scxml_test405_non_conflicting_transitions_in_parallel_both_execute() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", Some("r1b"), None, None, vec![named("tr_r1")], false)],
            ..Default::default()
        }),
    );
    r1_states.insert(StateId::new("r1b"), atomic(ActiveStateBody::default()));
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", Some("r2b"), None, None, vec![named("tr_r2")], false)],
            ..Default::default()
        }),
    );
    r2_states.insert(StateId::new("r2b"), atomic(ActiveStateBody::default()));
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(regions, Default::default(), vec![]),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t405", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("E", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1b", "par.r2.r2b"]);
    assert_eq!(host.take_log(), vec!["tr_r1", "tr_r2"]);
}

#[test]
fn scxml_test406_targetless_in_r1_vs_exiting_in_r2_document_order() {
    // r1 is targetless, r2 exits `par` (which exits r1a!) -> conflict; r1 is earlier in doc order so r1 wins.
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", None, None, None, vec![named("r1_stays")], false)],
            ..Default::default()
        }),
    );
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("E", Some("outside"), None, None, vec![named("r2_exits")], false)],
            ..Default::default()
        }),
    );
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(regions, Default::default(), vec![]),
    );
    states.insert(StateId::new("outside"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t406", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("E", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1a", "par.r2.r2a"]);
    assert_eq!(host.take_log(), vec!["r1_stays"]);
}

// ============================================================================
// Group 3: `StateIn` Guard Timing (W3C test354, test409, test412)
// ============================================================================

#[test]
fn scxml_test354_state_in_guard_sees_configuration_before_exit() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            on: vec![tr(
                "GO",
                Some("pass"),
                Some(GuardRef::StateIn(StateId::new("s0"))),
                None,
                vec![],
                false,
            )],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("pass"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t354", "s0", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("GO", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
}

#[test]
fn scxml_test409_state_in_guard_checks_sibling_parallel_region() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr(
                "CHECK",
                Some("r1_pass"),
                Some(GuardRef::StateIn(StateId::new("r2b"))),
                None,
                vec![],
                false,
            )],
            ..Default::default()
        }),
    );
    r1_states.insert(StateId::new("r1_pass"), atomic(ActiveStateBody::default()));
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("ADVANCE_R2", Some("r2b"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    r2_states.insert(StateId::new("r2b"), atomic(ActiveStateBody::default()));
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(regions, Default::default(), vec![]),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t409", "par", json!({}), states));
    e.start(&host).unwrap();
    let (rep1, _) = e
        .step(&EngineEvent::external("CHECK", Value::Null), &host)
        .unwrap();
    assert!(rep1.unhandled);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1a", "par.r2.r2a"]);

    e.step(&EngineEvent::external("ADVANCE_R2", Value::Null), &host)
        .unwrap();
    let (rep2, _) = e
        .step(&EngineEvent::external("CHECK", Value::Null), &host)
        .unwrap();
    assert!(!rep2.unhandled);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1_pass", "par.r2.r2b"]);
}

#[test]
fn scxml_test412_state_in_updates_between_microsteps_for_raised_event() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr(
                "GO",
                Some("r1b"),
                None,
                None,
                vec![raise("AFTER_MOVE", Value::Null)],
                false,
            )],
            ..Default::default()
        }),
    );
    r1_states.insert(StateId::new("r1b"), atomic(ActiveStateBody::default()));
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr(
                "AFTER_MOVE",
                Some("r2b"),
                Some(GuardRef::StateIn(StateId::new("r1b"))),
                None,
                vec![],
                false,
            )],
            ..Default::default()
        }),
    );
    r2_states.insert(StateId::new("r2b"), atomic(ActiveStateBody::default()));
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(regions, Default::default(), vec![]),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t412", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("GO", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1b", "par.r2.r2b"]);
}

#[test]
fn scxml_state_in_matches_short_key_rel_path_and_full_path() {
    let mut c_states = IndexMap::new();
    c_states.insert(
        StateId::new("leaf"),
        atomic(ActiveStateBody {
            on: vec![tr(
                "CHECK",
                Some("pass"),
                Some(GuardRef::AllOf(vec![
                    GuardRef::StateIn(StateId::new("leaf")),
                    GuardRef::StateIn(StateId::new("wrap.leaf")),
                    GuardRef::StateIn(StateId::new("m.wrap.leaf")),
                    GuardRef::StateIn(StateId::new("wrap")),
                ])),
                None,
                vec![],
                false,
            )],
            ..Default::default()
        }),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("wrap"),
        compound("leaf", c_states, Default::default(), vec![]),
    );
    states.insert(StateId::new("pass"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("m", "wrap", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("CHECK", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["pass"]);
}

// ============================================================================
// Group 4: Compound Internal Self-Transition vs. External vs. Targetless
// (W3C test403c, test504, test505)
// ============================================================================

#[test]
fn scxml_test504_compound_internal_self_transition_exits_descendants_keeps_compound() {
    let mut p_states = IndexMap::new();
    p_states.insert(
        StateId::new("c1"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_c1")],
            exit: vec![named("exit_c1")],
            on: vec![tr("NEXT", Some("c2"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    p_states.insert(
        StateId::new("c2"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_c2")],
            exit: vec![named("exit_c2")],
            ..Default::default()
        }),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("p"),
        compound(
            "c1",
            p_states,
            ActiveStateBody {
                entry: vec![named("enter_p")],
                exit: vec![named("exit_p")],
                on: vec![tr(
                    "RESET_INTERNAL",
                    Some("p"),
                    None,
                    None,
                    vec![named("act_reset")],
                    false,
                )],
                ..Default::default()
            },
            vec![],
        ),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t504", "p", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("NEXT", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["p.c2"]);
    let _ = host.take_log();

    e.step(&EngineEvent::external("RESET_INTERNAL", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["p.c1"]);
    // `p` MUST NOT exit or re-enter; only `c2` exits and `c1` (initial) enters!
    assert_eq!(host.take_log(), vec!["exit_c2", "act_reset", "enter_c1"]);
}

#[test]
fn scxml_test505_compound_external_self_transition_reenter_exits_and_reenters_compound() {
    let mut p_states = IndexMap::new();
    p_states.insert(
        StateId::new("c1"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_c1")],
            exit: vec![named("exit_c1")],
            on: vec![tr("NEXT", Some("c2"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    p_states.insert(
        StateId::new("c2"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_c2")],
            exit: vec![named("exit_c2")],
            ..Default::default()
        }),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("p"),
        compound(
            "c1",
            p_states,
            ActiveStateBody {
                entry: vec![named("enter_p")],
                exit: vec![named("exit_p")],
                on: vec![tr(
                    "RESET_EXTERNAL",
                    Some("p"),
                    None,
                    None,
                    vec![named("act_ext")],
                    true,
                )],
                ..Default::default()
            },
            vec![],
        ),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t505", "p", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("NEXT", Value::Null), &host)
        .unwrap();
    let _ = host.take_log();

    e.step(&EngineEvent::external("RESET_EXTERNAL", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["p.c1"]);
    assert_eq!(
        host.take_log(),
        vec!["exit_c2", "exit_p", "act_ext", "enter_p", "enter_c1"]
    );
}

#[test]
fn scxml_compound_targetless_transition_exits_nothing_and_preserves_child() {
    let mut p_states = IndexMap::new();
    p_states.insert(
        StateId::new("c1"),
        atomic(ActiveStateBody {
            on: vec![tr("NEXT", Some("c2"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    p_states.insert(
        StateId::new("c2"),
        atomic(ActiveStateBody {
            exit: vec![named("exit_c2")],
            ..Default::default()
        }),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("p"),
        compound(
            "c1",
            p_states,
            ActiveStateBody {
                exit: vec![named("exit_p")],
                on: vec![tr("PING", None, None, None, vec![named("act_ping")], false)],
                ..Default::default()
            },
            vec![],
        ),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t_targetless", "p", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("NEXT", Value::Null), &host)
        .unwrap();
    let _ = host.take_log();

    e.step(&EngineEvent::external("PING", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["p.c2"]);
    assert_eq!(host.take_log(), vec!["act_ping"]);
}

#[test]
fn scxml_atomic_internal_self_transition_exits_nothing_vs_reenter() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("a"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_a")],
            exit: vec![named("exit_a")],
            on: vec![
                tr("INT", Some("a"), None, None, vec![named("act_int")], false),
                tr("EXT", Some("a"), None, None, vec![named("act_ext")], true),
            ],
            ..Default::default()
        }),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("atomic_self", "a", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(host.take_log(), vec!["enter_a"]);

    e.step(&EngineEvent::external("INT", Value::Null), &host)
        .unwrap();
    assert_eq!(host.take_log(), vec!["act_int"]);

    e.step(&EngineEvent::external("EXT", Value::Null), &host)
        .unwrap();
    assert_eq!(host.take_log(), vec!["exit_a", "act_ext", "enter_a"]);
}

#[test]
fn scxml_parallel_internal_self_transition_resets_regions_without_exiting_parallel() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_r1a")],
            on: vec![tr("M1", Some("r1b"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    r1_states.insert(
        StateId::new("r1b"),
        atomic(ActiveStateBody {
            exit: vec![named("exit_r1b")],
            ..Default::default()
        }),
    );
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            entry: vec![named("enter_r2a")],
            exit: vec![named("exit_r2a")],
            ..Default::default()
        }),
    );
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            ActiveStateBody {
                entry: vec![named("enter_par")],
                exit: vec![named("exit_par")],
                on: vec![tr("RESET", Some("par"), None, None, vec![named("act_reset")], false)],
                ..Default::default()
            },
            vec![],
        ),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("par_internal", "par", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("M1", Value::Null), &host)
        .unwrap();
    let _ = host.take_log();

    e.step(&EngineEvent::external("RESET", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1a", "par.r2.r2a"]);
    let log = host.take_log();
    assert!(!log.contains(&"exit_par".to_owned()));
    assert!(!log.contains(&"enter_par".to_owned()));
    assert!(log.contains(&"exit_r1b".to_owned()));
    assert!(log.contains(&"act_reset".to_owned()));
    assert!(log.contains(&"enter_r1a".to_owned()));
}

// ============================================================================
// Group 5: Nested Parallel, History Inside Parallel, History -> History, Cross-Boundary
// (W3C test387, test579, test580)
// ============================================================================

#[test]
fn scxml_parallel_nested_inside_parallel_enters_all_regions_and_exits_cleanly() {
    let mut p1_states = IndexMap::new();
    p1_states.insert(StateId::new("p1a"), atomic(ActiveStateBody::default()));
    let mut p2_states = IndexMap::new();
    p2_states.insert(StateId::new("p2a"), atomic(ActiveStateBody::default()));
    let mut inner_regions = IndexMap::new();
    inner_regions.insert(
        StateId::new("p1"),
        compound("p1a", p1_states, Default::default(), vec![]),
    );
    inner_regions.insert(
        StateId::new("p2"),
        compound("p2a", p2_states, Default::default(), vec![]),
    );

    let mut q_states = IndexMap::new();
    q_states.insert(StateId::new("qa"), atomic(ActiveStateBody::default()));

    let mut outer_regions = IndexMap::new();
    outer_regions.insert(
        StateId::new("inner_par"),
        parallel(inner_regions, Default::default(), vec![]),
    );
    outer_regions.insert(
        StateId::new("q"),
        compound("qa", q_states, Default::default(), vec![]),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("outer_par"),
        parallel(
            outer_regions,
            ActiveStateBody {
                on: vec![tr("EXIT", Some("done"), None, None, vec![], false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(StateId::new("done"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("nested_par", "outer_par", json!({}), states));
    e.start(&host).unwrap();
    assert_valid_configuration(&e);
    assert_eq!(
        e.active_leaf_rel_ids(),
        vec![
            "outer_par.inner_par.p1.p1a",
            "outer_par.inner_par.p2.p2a",
            "outer_par.q.qa"
        ]
    );
    e.step(&EngineEvent::external("EXIT", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.status(), MachineStatus::Done);
}

#[test]
fn scxml_test387_shallow_and_deep_history_inside_parallel_state() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr("R1_GO", Some("r1b"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    r1_states.insert(StateId::new("r1b"), atomic(ActiveStateBody::default()));

    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("R2_GO", Some("r2b"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    r2_states.insert(StateId::new("r2b"), atomic(ActiveStateBody::default()));

    let mut regions = IndexMap::new();
    regions.insert(StateId::new("par_dh"), history(true, None));
    regions.insert(StateId::new("par_sh"), history(false, None));
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            ActiveStateBody {
                on: vec![tr("PAUSE", Some("paused"), None, None, vec![], false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(
        StateId::new("paused"),
        atomic(ActiveStateBody {
            on: vec![
                tr("RESUME_DEEP", Some("par_dh"), None, None, vec![], false),
                tr("RESUME_SHALLOW", Some("par_sh"), None, None, vec![], false),
            ],
            ..Default::default()
        }),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t387", "par", json!({}), states));
    e.start(&host).unwrap();
    assert_valid_configuration(&e);
    e.step(&EngineEvent::external("R1_GO", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("R2_GO", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1b", "par.r2.r2b"]);

    e.step(&EngineEvent::external("PAUSE", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["paused"]);

    // Deep history on Parallel restores BOTH r1.r1b and r2.r2b!
    e.step(&EngineEvent::external("RESUME_DEEP", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1b", "par.r2.r2b"]);

    // Shallow history on Parallel restores regions r1 & r2 at their initial children (r1a, r2a)!
    e.step(&EngineEvent::external("PAUSE", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("RESUME_SHALLOW", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["par.r1.r1a", "par.r2.r2a"]);
}

#[test]
fn scxml_test579_history_default_target_fallback_when_never_entered() {
    let mut c_states = IndexMap::new();
    c_states.insert(StateId::new("h"), history(false, Some("c2")));
    c_states.insert(StateId::new("c1"), atomic(ActiveStateBody::default()));
    c_states.insert(StateId::new("c2"), atomic(ActiveStateBody::default()));
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("start"),
        atomic(ActiveStateBody {
            on: vec![tr("GO_H", Some("h"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("c"),
        compound("c1", c_states, Default::default(), vec![]),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t579", "start", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("GO_H", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["c.c2"]);
}

#[test]
fn scxml_test580_history_default_target_points_to_another_history() {
    let mut inner_states = IndexMap::new();
    inner_states.insert(StateId::new("inner_h"), history(false, Some("in2")));
    inner_states.insert(StateId::new("in1"), atomic(ActiveStateBody::default()));
    inner_states.insert(StateId::new("in2"), atomic(ActiveStateBody::default()));

    let mut outer_states = IndexMap::new();
    outer_states.insert(StateId::new("outer_h"), history(false, Some("inner_h")));
    outer_states.insert(
        StateId::new("inner"),
        compound("in1", inner_states, Default::default(), vec![]),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("start"),
        atomic(ActiveStateBody {
            on: vec![tr("GO", Some("outer_h"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("outer"),
        compound("inner", outer_states, Default::default(), vec![]),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t580", "start", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("GO", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["outer.inner.in2"]);
}

#[test]
fn scxml_cross_boundary_history_without_default_enters_ancestors_and_initial() {
    // Transition from `start` directly to `outer.inner.inner_h` (never entered, no default target).
    // Must enter `outer`, `inner`, and `inner`'s initial child `in1`!
    let mut inner_states = IndexMap::new();
    inner_states.insert(StateId::new("inner_h"), history(false, None));
    inner_states.insert(StateId::new("in1"), atomic(ActiveStateBody::default()));

    let mut outer_states = IndexMap::new();
    outer_states.insert(
        StateId::new("inner"),
        compound("in1", inner_states, Default::default(), vec![]),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("start"),
        atomic(ActiveStateBody {
            on: vec![tr("JUMP", Some("inner_h"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("outer"),
        compound("inner", outer_states, Default::default(), vec![]),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("cross_h", "start", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("JUMP", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["outer.inner.in1"]);
}

#[test]
fn scxml_cross_boundary_deep_history_into_nested_parallel_restores_all_regions() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1a"),
        atomic(ActiveStateBody {
            on: vec![tr("R1B", Some("r1b"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    r1_states.insert(StateId::new("r1b"), atomic(ActiveStateBody::default()));
    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2a"),
        atomic(ActiveStateBody {
            on: vec![tr("R2B", Some("r2b"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    r2_states.insert(StateId::new("r2b"), atomic(ActiveStateBody::default()));
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound("r1a", r1_states, Default::default(), vec![]),
    );
    regions.insert(
        StateId::new("r2"),
        compound("r2a", r2_states, Default::default(), vec![]),
    );

    let mut wrap_states = IndexMap::new();
    wrap_states.insert(StateId::new("wrap_dh"), history(true, None));
    wrap_states.insert(
        StateId::new("par"),
        parallel(regions, Default::default(), vec![]),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("wrap"),
        compound(
            "par",
            wrap_states,
            ActiveStateBody {
                on: vec![tr("LEAVE", Some("away"), None, None, vec![], false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(
        StateId::new("away"),
        atomic(ActiveStateBody {
            on: vec![tr("RETURN", Some("wrap_dh"), None, None, vec![], false)],
            ..Default::default()
        }),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("deep_par_h", "wrap", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("R1B", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("R2B", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("LEAVE", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["away"]);

    e.step(&EngineEvent::external("RETURN", Value::Null), &host)
        .unwrap();
    assert_valid_configuration(&e);
    assert_eq!(
        e.active_leaf_rel_ids(),
        vec!["wrap.par.r1.r1b", "wrap.par.r2.r2b"]
    );
}

#[test]
fn scxml_history_records_latest_visit_across_multiple_exits() {
    let mut c_states = IndexMap::new();
    c_states.insert(StateId::new("ch"), history(false, None));
    c_states.insert(
        StateId::new("c1"),
        atomic(ActiveStateBody {
            on: vec![tr("TO_C2", Some("c2"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    c_states.insert(
        StateId::new("c2"),
        atomic(ActiveStateBody {
            on: vec![tr("TO_C3", Some("c3"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    c_states.insert(StateId::new("c3"), atomic(ActiveStateBody::default()));

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("c"),
        compound(
            "c1",
            c_states,
            ActiveStateBody {
                on: vec![tr("OUT", Some("out"), None, None, vec![], false)],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(
        StateId::new("out"),
        atomic(ActiveStateBody {
            on: vec![tr("BACK", Some("ch"), None, None, vec![], false)],
            ..Default::default()
        }),
    );

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("multi_h", "c", json!({}), states));
    e.start(&host).unwrap();
    e.step(&EngineEvent::external("TO_C2", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("OUT", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("BACK", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["c.c2"]);

    e.step(&EngineEvent::external("TO_C3", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("OUT", Value::Null), &host)
        .unwrap();
    e.step(&EngineEvent::external("BACK", Value::Null), &host)
        .unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["c.c3"]);
}

// ============================================================================
// Group 6: One-Shot `on_done` Semantics & `FinalOutput` Payload
// (W3C test372, test416, test417, test422)
// ============================================================================

#[test]
fn scxml_test372_targetless_on_done_fires_once_and_does_not_infinite_loop() {
    let mut sub_states = IndexMap::new();
    sub_states.insert(StateId::new("sub_done"), final_state(None));
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("sub"),
        compound(
            "sub_done",
            sub_states,
            ActiveStateBody {
                on: vec![tr("NEXT", Some("finish"), None, None, vec![], false)],
                ..Default::default()
            },
            vec![outcome(None, None, None, vec![named("on_done_once")])],
        ),
    );
    states.insert(StateId::new("finish"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t372", "sub", json!({}), states));
    e.start(&host).expect("targetless on_done must not infinite-loop");
    assert_valid_configuration(&e);
    assert_eq!(e.active_leaf_rel_ids(), vec!["sub.sub_done"]);
    assert_eq!(host.take_log(), vec!["on_done_once"]);

    e.step(&EngineEvent::external("NEXT", Value::Null), &host)
        .unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
}

#[test]
fn scxml_test416_child_final_static_output_arrives_in_on_done_payload() {
    let mut sub_states = IndexMap::new();
    sub_states.insert(
        StateId::new("sub_done"),
        final_state(Some(FinalOutput::Static(json!({"answer": 42})))),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("sub"),
        compound(
            "sub_done",
            sub_states,
            Default::default(),
            vec![outcome(
                Some("finish"),
                None,
                Some(AssignRef::StarlarkSlot(CallableId(1))),
                vec![],
            )],
        ),
    );
    states.insert(StateId::new("finish"), final_state(None));

    let host = ScxmlHost::new();
    host.set_assign(1, |ctx, ev| {
        let mut next = ctx.clone();
        next["received"] = ev.payload()["output"].clone();
        Ok(next)
    });

    let (mut e, _) = new_engine(machine("t416", "sub", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
    assert_eq!(e.context()["received"], json!({"answer": 42}));
}

#[test]
fn scxml_test417_child_final_dynamic_slot_output_arrives_in_on_done_payload() {
    let mut sub_states = IndexMap::new();
    sub_states.insert(
        StateId::new("sub_done"),
        final_state(Some(FinalOutput::DynamicSlot(CallableId(5)))),
    );
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("sub"),
        compound(
            "sub_done",
            sub_states,
            Default::default(),
            vec![outcome(
                Some("finish"),
                Some(GuardRef::Named("check_output".into())),
                Some(AssignRef::StarlarkSlot(CallableId(6))),
                vec![],
            )],
        ),
    );
    states.insert(StateId::new("finish"), final_state(None));

    let host = ScxmlHost::new();
    host.set_final_slot(5, |ctx| json!({"sum": ctx["x"].as_i64().unwrap() + 10}));
    host.set_guard("check_output", |_ctx, ev| {
        Ok(ev.payload()["output"]["sum"] == json!(15))
    });
    host.set_assign(6, |ctx, ev| {
        let mut next = ctx.clone();
        next["got"] = ev.payload()["output"]["sum"].clone();
        Ok(next)
    });

    let (mut e, _) = new_engine(machine("t417", "sub", json!({"x": 5}), states));
    e.start(&host).unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
    assert_eq!(e.context()["got"], json!(15));
}

#[test]
fn scxml_test422_nested_compound_and_parallel_on_done_cascades_cleanly() {
    let mut r1_states = IndexMap::new();
    r1_states.insert(StateId::new("r1_f"), final_state(Some(FinalOutput::Static(json!(1)))));
    let mut r2_states = IndexMap::new();
    r2_states.insert(StateId::new("r2_f"), final_state(Some(FinalOutput::Static(json!(2)))));
    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        compound(
            "r1_f",
            r1_states,
            Default::default(),
            vec![outcome(None, None, None, vec![named("r1_done_act")])],
        ),
    );
    regions.insert(
        StateId::new("r2"),
        compound(
            "r2_f",
            r2_states,
            Default::default(),
            vec![outcome(None, None, None, vec![named("r2_done_act")])],
        ),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            Default::default(),
            vec![outcome(Some("all_done"), None, None, vec![named("par_done_act")])],
        ),
    );
    states.insert(StateId::new("all_done"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("t422", "par", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
    assert_eq!(
        host.take_log(),
        vec!["r1_done_act", "r2_done_act", "par_done_act"]
    );
}

#[test]
fn scxml_parallel_nested_inside_parallel_on_done_cascades_inner_then_outer() {
    let mut a_states = IndexMap::new();
    a_states.insert(StateId::new("af"), final_state(None));
    let mut b_states = IndexMap::new();
    b_states.insert(StateId::new("bf"), final_state(None));
    let mut inner_regions = IndexMap::new();
    inner_regions.insert(
        StateId::new("a"),
        compound("af", a_states, Default::default(), vec![]),
    );
    inner_regions.insert(
        StateId::new("b"),
        compound("bf", b_states, Default::default(), vec![]),
    );

    let mut c_states = IndexMap::new();
    c_states.insert(StateId::new("cf"), final_state(None));

    let mut outer_regions = IndexMap::new();
    outer_regions.insert(
        StateId::new("inner_par"),
        parallel(
            inner_regions,
            Default::default(),
            vec![outcome(None, None, None, vec![named("inner_par_done")])],
        ),
    );
    outer_regions.insert(
        StateId::new("c"),
        compound("cf", c_states, Default::default(), vec![]),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("outer_par"),
        parallel(
            outer_regions,
            Default::default(),
            vec![outcome(Some("done"), None, None, vec![named("outer_par_done")])],
        ),
    );
    states.insert(StateId::new("done"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, _) = new_engine(machine("nested_par_done", "outer_par", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
    assert_eq!(host.take_log(), vec!["inner_par_done", "outer_par_done"]);
}

#[test]
fn scxml_on_done_guard_false_does_not_loop_and_subsequent_event_leaves() {
    let mut sub_states = IndexMap::new();
    sub_states.insert(StateId::new("sf"), final_state(None));
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("sub"),
        compound(
            "sf",
            sub_states,
            ActiveStateBody {
                on: vec![tr("FORCE", Some("done"), None, None, vec![], false)],
                ..Default::default()
            },
            vec![outcome(
                Some("done"),
                Some(GuardRef::Named("never".into())),
                None,
                vec![],
            )],
        ),
    );
    states.insert(StateId::new("done"), final_state(None));

    let host = ScxmlHost::new();
    host.set_guard("never", |_, _| Ok(false));
    let (mut e, _) = new_engine(machine("guarded_done", "sub", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.status(), MachineStatus::Running);
    assert_eq!(e.active_leaf_rel_ids(), vec!["sub.sf"]);

    e.step(&EngineEvent::external("FORCE", Value::Null), &host)
        .unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
}

// ============================================================================
// Group 7: Full Feature Coverage (`SendTo`, `Emit`, `Log`, Dynamic `after`, `TraceRecord`)
// ============================================================================

#[test]
fn scxml_send_to_parent_child_and_self_actor_immediate_and_delayed() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            entry: vec![
                ActionDef::SendTo {
                    target: SendTarget::Parent,
                    event: "TO_PARENT".into(),
                    payload: json!({"p": 1}),
                    delay: None,
                    id: None,
                },
                ActionDef::SendTo {
                    target: SendTarget::Child("worker_1".into()),
                    event: "TO_CHILD".into(),
                    payload: json!({"c": 2}),
                    delay: None,
                    id: None,
                },
                ActionDef::SendTo {
                    target: SendTarget::SelfActor,
                    event: "SELF_NOW".into(),
                    payload: json!({"s": 3}),
                    delay: None,
                    id: None,
                },
            ],
            on: vec![tr(
                "SELF_NOW",
                Some("s1"),
                None,
                None,
                vec![ActionDef::SendTo {
                    target: SendTarget::SelfActor,
                    event: "SELF_LATER".into(),
                    payload: json!({"s": 4}),
                    delay: Some(DelayRef::FixedMs(25)),
                    id: Some("self_timer".into()),
                }],
                false,
            )],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s1"),
        atomic(ActiveStateBody {
            on: vec![tr("SELF_LATER", Some("done"), None, None, vec![], false)],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("done"), final_state(None));

    let host = ScxmlHost::new();
    let (mut e, clock) = new_engine(machine("send_to", "s0", json!({}), states));
    e.start(&host).unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["s1"]);

    let sent = host.take_sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], (SendTarget::Parent, "TO_PARENT".into(), json!({"p": 1})));
    assert_eq!(
        sent[1],
        (
            SendTarget::Child("worker_1".into()),
            "TO_CHILD".into(),
            json!({"c": 2})
        )
    );

    clock.advance_ms(25.0);
    let ev = e.pop_due_timer(clock.now_ms()).expect("delayed self send due");
    e.step(&ev, &host).unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
}

#[test]
fn scxml_emit_static_and_dynamic_slot_and_log_actions() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            entry: vec![
                ActionDef::Emit {
                    event: "STATIC_EV".into(),
                    payload: EmitPayload::Static(json!({"k": "v"})),
                },
                ActionDef::Emit {
                    event: "DYN_EV".into(),
                    payload: EmitPayload::DynamicSlot(CallableId(3)),
                },
                ActionDef::Log {
                    expr: json!({"msg": "hello"}),
                },
            ],
            ..Default::default()
        }),
    );

    let host = ScxmlHost::new();
    host.set_emit_slot(3, |ctx, _| Ok(json!({"count": ctx["count"]})));

    let (mut e, _) = new_engine(machine("emit_log", "s0", json!({"count": 9}), states));
    e.start(&host).unwrap();

    let emitted = e.take_emitted();
    assert_eq!(emitted.len(), 2);
    assert_eq!(
        emitted[0],
        starness_runtime::engine::EmittedEvent {
            event: "STATIC_EV".to_owned(),
            payload: json!({"k": "v"}),
        }
    );
    assert_eq!(
        emitted[1],
        starness_runtime::engine::EmittedEvent {
            event: "DYN_EV".to_owned(),
            payload: json!({"count": 9}),
        }
    );

    let host_emitted = host.take_emitted();
    assert_eq!(host_emitted.len(), 2);
    assert_eq!(host_emitted[0].0, "STATIC_EV");
    assert_eq!(host_emitted[1], ("DYN_EV".into(), json!({"count": 9})));

    let logs = e.take_logs();
    assert_eq!(
        logs,
        vec![starness_runtime::engine::LogEntry {
            label: None,
            value: json!({"msg": "hello"}),
        }]
    );
}

#[test]
fn scxml_dynamic_after_delay_named_and_starlark_slot_and_cancellation() {
    let mut states = IndexMap::new();
    states.insert(
        StateId::new("s0"),
        atomic(ActiveStateBody {
            after: vec![AfterDef {
                delay: DelayRef::Named("named_backoff".into()),
                outcomes: vec![outcome(Some("s1"), None, None, vec![])],
                span: None,
            }],
            ..Default::default()
        }),
    );
    states.insert(
        StateId::new("s1"),
        atomic(ActiveStateBody {
            after: vec![AfterDef {
                delay: DelayRef::StarlarkSlot(CallableId(7)),
                outcomes: vec![outcome(Some("done"), None, None, vec![])],
                span: None,
            }],
            ..Default::default()
        }),
    );
    states.insert(StateId::new("done"), final_state(None));

    let host = ScxmlHost::new();
    host.set_delay_named("named_backoff", |ctx, _| {
        Ok(ctx["d1"].as_f64().unwrap())
    });
    host.set_delay_slot(7, |ctx, _| Ok(ctx["d2"].as_f64().unwrap()));

    let (mut e, clock) = new_engine(machine("dyn_after", "s0", json!({"d1": 30, "d2": 50}), states));
    e.start(&host).unwrap();
    assert_eq!(e.next_timer_due_ms(), Some(30.0));

    clock.advance_ms(29.0);
    assert!(e.pop_due_timer(clock.now_ms()).is_none());
    clock.advance_ms(1.0);
    let ev1 = e.pop_due_timer(clock.now_ms()).unwrap();
    e.step(&ev1, &host).unwrap();
    assert_eq!(e.active_leaf_rel_ids(), vec!["s1"]);
    assert_eq!(e.next_timer_due_ms(), Some(80.0));

    clock.advance_ms(50.0);
    let ev2 = e.pop_due_timer(clock.now_ms()).unwrap();
    e.step(&ev2, &host).unwrap();
    assert_eq!(e.status(), MachineStatus::Done);
}

#[test]
fn scxml_deterministic_trace_record_ordering_across_macrosteps() {
    let src = r#"
S = state_space("a", "b", "c")
chart = statechart(
    id = "trace_order",
    initial = S.a,
    states = {
        S.a: state(on = [transition(event = "GO", target = S.b)]),
        S.b: state(always = S.c),
        S.c: final_state(),
    },
)
"#;
    let chart = compile_starlark_str("trace_order.star", src, None).unwrap();
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).unwrap();
    let hub = runner.trace_hub();
    runner.send("GO").unwrap();
    assert!(runner.is_done());

    let records = hub.history();
    assert!(records.len() >= 2);
    for (i, rec) in records.iter().enumerate() {
        assert_eq!(rec.seq, (i as u64) + 1);
    }
    assert!(matches!(records[0].event, TraceEvent::Started { .. }));
    assert!(matches!(
        records[1].event,
        TraceEvent::Transition { ref event, .. } if event.event_type == "GO"
    ));
}

// ============================================================================
// Group 8: Real `ChartEngineHost` + Compiled `.star` End-to-End Integration
// ============================================================================

#[test]
fn starlark_e2e_child_final_dynamic_output_flows_into_compound_on_done_reducer() {
    let src = r#"
Ctx = record(x = field(int, 6), result = field(int, 0))
S = state_space("work", "step1", "work_done", "finished")
chart = statechart(
    id = "child_output",
    initial = S.work,
    context = Ctx(),
    states = {
        S.work: compound_state(
            initial = S.step1,
            on_done = outcome(
                target = S.finished,
                assign = lambda ctx, ev: update(ctx, result = ev["output"]["doubled"]),
            ),
            states = {
                S.step1: state(on = [transition(event = "COMPLETE", target = S.work_done)]),
                S.work_done: final_state(output = lambda ctx: {"doubled": ctx.x * 2}),
            },
        ),
        S.finished: final_state(output = lambda ctx: {"final_result": ctx.result}),
    },
)
"#;
    let chart = compile_starlark_str("child_output.star", src, None).unwrap();
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).unwrap();
    runner.send("COMPLETE").unwrap();
    assert!(runner.is_done());
    assert_eq!(runner.context()["result"], json!(12));
    assert_eq!(runner.output(), &json!({"final_result": 12}));
}

#[test]
fn starlark_e2e_compound_internal_self_transition_and_targetless_on_done() {
    let src = r#"
Ctx = record(entries = field(int, 0), dones = field(int, 0))
S = state_space("box", "s1", "s2", "bf", "end")
chart = statechart(
    id = "box_scxml",
    initial = S.box,
    context = Ctx(),
    states = {
        S.box: compound_state(
            initial = S.s1,
            on = [
                transition(event = "RESET", target = S.box),
                transition(event = "EXIT", target = S.end),
            ],
            on_done = outcome(assign = lambda ctx, _ev: update(ctx, dones = ctx.dones + 1)),
            states = {
                S.s1: state(
                    on = [
                        transition(
                            event = "NEXT",
                            target = S.s2,
                            assign = lambda ctx, _ev: update(ctx, entries = ctx.entries + 1),
                        ),
                    ],
                ),
                S.s2: state(on = [transition(event = "FIN", target = S.bf)]),
                S.bf: final_state(),
            },
        ),
        S.end: final_state(),
    },
)
"#;
    let chart = compile_starlark_str("box_scxml.star", src, None).unwrap();
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).unwrap();
    runner.send("NEXT").unwrap();
    assert_eq!(runner.active_states(), vec!["box.s2"]);

    // Internal self-transition on compound `box` resets child to `s1`.
    runner.send("RESET").unwrap();
    assert_eq!(runner.active_states(), vec!["box.s1"]);

    // Enter `bf`: targetless `on_done` increments `dones` exactly once without infinite looping.
    runner.send("NEXT").unwrap();
    runner.send("FIN").unwrap();
    assert!(!runner.is_done());
    assert_eq!(runner.active_states(), vec!["box.bf"]);
    assert_eq!(runner.context()["dones"], json!(1));

    runner.send("EXIT").unwrap();
    assert!(runner.is_done());
}

#[test]
fn starlark_e2e_dynamic_after_delay_emit_and_guards() {
    let src = r#"
Ctx = record(delay_ms = field(int, 40), fired = field(bool, False))
S = state_space("waiting", "done")
chart = statechart(
    id = "dyn_star",
    initial = S.waiting,
    context = Ctx(),
    states = {
        S.waiting: state(
            entry = [emit_event(event = "READY", payload = lambda ctx, _ev: {"d": ctx.delay_ms})],
            after = [
                after(
                    delay = lambda ctx, _ev: ctx.delay_ms,
                    outcomes = outcome(
                        target = S.done,
                        guard = lambda ctx, _ev: ctx.delay_ms > 0,
                        assign = lambda ctx, _ev: update(ctx, fired = True),
                    ),
                ),
            ],
        ),
        S.done: final_state(output = lambda ctx: {"fired": ctx.fired}),
    },
)
"#;
    let chart = compile_starlark_str("dyn_star.star", src, None).unwrap();
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).unwrap();
    let emitted = runner.take_emitted();
    assert_eq!(
        emitted,
        vec![starness_runtime::engine::EmittedEvent {
            event: "READY".to_owned(),
            payload: json!({"d": 40}),
        }]
    );

    runner.advance_ms(39.0).unwrap();
    assert!(!runner.is_done());
    runner.advance_ms(1.0).unwrap();
    assert!(runner.is_done());
    assert_eq!(runner.output(), &json!({"fired": true}));
}

#[test]
fn starlark_e2e_parallel_nested_history_and_sendto_self() {
    let src = r#"
S = state_space("wrap", "wrap_dh", "par", "r1", "r1a", "r1b", "r2", "r2a", "r2b", "paused", "done")
chart = statechart(
    id = "par_hist_star",
    initial = S.wrap,
    states = {
        S.wrap: compound_state(
            initial = S.par,
            on = [
                transition(event = "PAUSE", target = S.paused),
                transition(event = "FINISH", target = S.done),
            ],
            states = {
                S.wrap_dh: deep_history(),
                S.par: parallel_state(
                    states = {
                        S.r1: compound_state(
                            initial = S.r1a,
                            states = {
                                S.r1a: state(
                                    on = [
                                        transition(
                                            event = "ADVANCE",
                                            target = S.r1b,
                                            actions = [send_to(to = "self", event = "R2_ADVANCE")],
                                        ),
                                    ],
                                ),
                                S.r1b: state(),
                            },
                        ),
                        S.r2: compound_state(
                            initial = S.r2a,
                            states = {
                                S.r2a: state(on = [transition(event = "R2_ADVANCE", target = S.r2b)]),
                                S.r2b: state(),
                            },
                        ),
                    },
                ),
            },
        ),
        S.paused: state(on = [transition(event = "RESUME", target = S.wrap_dh)]),
        S.done: final_state(),
    },
)
"#;
    let chart = compile_starlark_str("par_hist_star.star", src, None).unwrap();
    let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).unwrap();
    runner.send("ADVANCE").unwrap();
    assert_eq!(
        runner.active_states(),
        vec!["wrap.par.r1.r1b", "wrap.par.r2.r2b"]
    );

    runner.send("PAUSE").unwrap();
    assert_eq!(runner.active_states(), vec!["paused"]);

    runner.send("RESUME").unwrap();
    assert_eq!(
        runner.active_states(),
        vec!["wrap.par.r1.r1b", "wrap.par.r2.r2b"]
    );

    runner.send("FINISH").unwrap();
    assert!(runner.is_done());
}
