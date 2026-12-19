#![no_main]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arbitrary::Arbitrary;
use indexmap::IndexMap;
use libfuzzer_sys::fuzz_target;
use serde_json::{Value, json};
use starness_ir::{
    ActiveStateBody, AfterDef, DelayRef, EffectSpec, FinalOutput, InvokeDef, MachineDef,
    MachineSchema, MachineSpans, OutcomeDef, SendTarget, StateId, StateKind, StateNodeDef,
    TransitionDef, TransitionKind, ValueExpr,
};
use starness_runtime::ChartRuntimeError;
use starness_runtime::engine::{
    Engine, EngineClock, EngineEvent, EngineHost, EngineSnapshot, IrGraph, MachineStatus,
    SimulatedClock,
};

const TOKENS: &[&str] = &[
    "",
    "unknown",
    "work",
    "work.inner",
    "work.inner.inner_a",
    "work.inner.inner_b",
    "work.work_h",
    "work.work_dh",
    "par",
    "par.r1",
    "par.r1.r1_a",
    "par.r1.r1_b",
    "par.r1.r1_done",
    "par.r2",
    "par.r2.r2_a",
    "par.r2.r2_done",
    "paused",
    "done",
];

const EVENTS: &[&str] = &[
    "IN_NEXT",
    "IN_BACK",
    "PAUSE",
    "RESUME_S",
    "RESUME_D",
    "GO_PAR",
    "BACK_WORK",
    "R1_NEXT",
    "R1_FIN",
    "R2_FIN",
    "GUARDED",
    "FINISH",
    "UNKNOWN",
];

#[derive(Debug, Arbitrary)]
struct FuzzRehydrateInput {
    active_indices: Vec<u8>,
    raw_active: Vec<String>,
    history_pairs: Vec<(u8, u8)>,
    deep_history_pairs: Vec<(u8, Vec<u8>)>,
    context_kind: u8,
    status_kind: u8,
    follow_up_events: Vec<u8>,
}

struct NoopHost;

impl EngineHost for NoopHost {
    fn eval_guard_named(&self, _: &str, _: &Value, _: &EngineEvent) -> Result<bool, ChartRuntimeError> {
        Ok(true)
    }
    fn eval_guard_slot(&self, _: starness_ir::CallableId, _: &Value, _: &EngineEvent) -> Result<bool, ChartRuntimeError> {
        Ok(true)
    }
    fn eval_assign_slot(&self, _: starness_ir::CallableId, ctx: &Value, _: &EngineEvent) -> Result<Value, ChartRuntimeError> {
        Ok(ctx.clone())
    }
    fn eval_action_named(&self, _: &str, _: &mut Value, _: &EngineEvent) -> Result<(), ChartRuntimeError> {
        Ok(())
    }
    fn eval_emit_slot(&self, _: starness_ir::CallableId, _: &Value, _: &EngineEvent) -> Result<Value, ChartRuntimeError> {
        Ok(Value::Null)
    }
    fn eval_delay_named(&self, _: &str, _: &Value, _: &EngineEvent) -> Result<f64, ChartRuntimeError> {
        Ok(10.0)
    }
    fn eval_delay_slot(&self, _: starness_ir::CallableId, _: &Value, _: &EngineEvent) -> Result<f64, ChartRuntimeError> {
        Ok(10.0)
    }
    fn eval_final_output_slot(&self, _: &str, _: starness_ir::CallableId, _: &Value) -> Result<Value, ChartRuntimeError> {
        Ok(Value::Null)
    }
    fn on_emitted(&self, _: &str, _: &Value) {}
    fn on_send_to(&self, _: &SendTarget, _: &str, _: &Value) {}
}

fn assert_valid_configuration(engine: &Engine) {
    let graph = engine.graph();
    let active: HashSet<_> = engine.active_configuration().into_iter().collect();
    assert!(!active.is_empty());
    for &nid in &active {
        let node = graph.node(nid);
        assert!(!node.is_history);
        let mut cur = node.parent;
        while let Some(p) = cur {
            assert!(active.contains(&p));
            cur = graph.node(p).parent;
        }
    }
    let root_active = graph.root_children.iter().filter(|c| active.contains(c)).count();
    assert_eq!(root_active, 1);
    for &nid in &active {
        let node = graph.node(nid);
        if node.is_compound {
            let count = node.children.iter().filter(|c| active.contains(c)).count();
            assert_eq!(count, 1);
        } else if node.is_parallel {
            for &region in &node.children {
                if !graph.node(region).is_history {
                    assert!(active.contains(&region));
                }
            }
        }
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

fn tr(event: &str, target: &str) -> TransitionDef {
    TransitionDef {
        event: event.to_owned(),
        kind: TransitionKind::Transition {
            target: Some(StateId::new(target)),
            guard: None,
            actions: vec![],
            assign: None,
            reenter: false,
        },
        description: None,
        span: None,
    }
}

fn outcome(target: &str) -> OutcomeDef {
    OutcomeDef {
        target: Some(StateId::new(target)),
        guard: None,
        actions: vec![],
        assign: None,
        reenter: false,
        description: None,
        span: None,
    }
}

fn build_machine() -> MachineDef {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1_a"),
        node(StateKind::Atomic(ActiveStateBody {
            on: vec![
                tr("R1_NEXT", "r1_b"),
                TransitionDef {
                    event: "GUARDED".into(),
                    kind: TransitionKind::Forbid,
                    description: None,
                    span: None,
                },
            ],
            after: vec![AfterDef {
                delay: DelayRef::FixedMs(20),
                outcomes: vec![outcome("r1_b")],
                span: None,
            }],
            invoke: vec![InvokeDef {
                id: Some("r1_job".into()),
                effect: EffectSpec::Custom {
                    service: "r1_job".into(),
                    input: ValueExpr::null(),
                },
                on_done: vec![outcome("r1_done")],
                on_error: vec![outcome("r1_b")],
                span: None,
            }],
            ..Default::default()
        })),
    );
    r1_states.insert(
        StateId::new("r1_b"),
        node(StateKind::Atomic(ActiveStateBody {
            on: vec![tr("R1_FIN", "r1_done")],
            ..Default::default()
        })),
    );
    r1_states.insert(
        StateId::new("r1_done"),
        node(StateKind::Final {
            entry: vec![],
            exit: vec![],
            output: None,
        }),
    );

    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2_a"),
        node(StateKind::Atomic(ActiveStateBody {
            on: vec![tr("R2_FIN", "r2_done")],
            ..Default::default()
        })),
    );
    r2_states.insert(
        StateId::new("r2_done"),
        node(StateKind::Final {
            entry: vec![],
            exit: vec![],
            output: None,
        }),
    );

    let mut regions = IndexMap::new();
    regions.insert(
        StateId::new("r1"),
        node(StateKind::Compound {
            initial: StateId::new("r1_a"),
            states: r1_states,
            body: ActiveStateBody::default(),
            on_done: vec![],
        }),
    );
    regions.insert(
        StateId::new("r2"),
        node(StateKind::Compound {
            initial: StateId::new("r2_a"),
            states: r2_states,
            body: ActiveStateBody::default(),
            on_done: vec![],
        }),
    );

    let mut inner_states = IndexMap::new();
    inner_states.insert(
        StateId::new("inner_a"),
        node(StateKind::Atomic(ActiveStateBody {
            on: vec![tr("IN_NEXT", "inner_b")],
            ..Default::default()
        })),
    );
    inner_states.insert(
        StateId::new("inner_b"),
        node(StateKind::Atomic(ActiveStateBody {
            on: vec![tr("IN_BACK", "inner_a")],
            ..Default::default()
        })),
    );

    let mut work_states = IndexMap::new();
    work_states.insert(
        StateId::new("work_h"),
        node(StateKind::History {
            deep: false,
            default_target: Some(StateId::new("inner")),
        }),
    );
    work_states.insert(
        StateId::new("work_dh"),
        node(StateKind::History {
            deep: true,
            default_target: Some(StateId::new("inner")),
        }),
    );
    work_states.insert(
        StateId::new("inner"),
        node(StateKind::Compound {
            initial: StateId::new("inner_a"),
            states: inner_states,
            body: ActiveStateBody::default(),
            on_done: vec![],
        }),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("work"),
        node(StateKind::Compound {
            initial: StateId::new("inner"),
            states: work_states,
            body: ActiveStateBody {
                on: vec![tr("PAUSE", "paused"), tr("GO_PAR", "par")],
                ..Default::default()
            },
            on_done: vec![],
        }),
    );
    states.insert(
        StateId::new("par"),
        node(StateKind::Parallel {
            states: regions,
            body: ActiveStateBody {
                on: vec![tr("GUARDED", "paused"), tr("BACK_WORK", "work")],
                ..Default::default()
            },
            on_done: vec![outcome("done")],
        }),
    );
    states.insert(
        StateId::new("paused"),
        node(StateKind::Atomic(ActiveStateBody {
            on: vec![
                tr("RESUME_S", "work_h"),
                tr("RESUME_D", "work_dh"),
                tr("FINISH", "done"),
            ],
            ..Default::default()
        })),
    );
    states.insert(
        StateId::new("done"),
        node(StateKind::Final {
            entry: vec![],
            exit: vec![],
            output: Some(FinalOutput::Static(json!({"done": true}))),
        }),
    );

    MachineDef {
        id: "fuzz".into(),
        initial: StateId::new("work"),
        context: json!({"c": 0}),
        states,
        output: None,
        description: None,
        budget: None,
        schema: MachineSchema::default(),
        span: None,
        spans: MachineSpans::default(),
    }
}

fuzz_target!(|input: FuzzRehydrateInput| {
    let ir = build_machine();
    let graph = Arc::new(IrGraph::from_ir(&ir));
    let clock = Arc::new(SimulatedClock::new());
    let mut engine = Engine::new(graph, clock.clone());
    let host = NoopHost;

    let mut active_states: Vec<String> = input
        .active_indices
        .iter()
        .take(12)
        .map(|&i| TOKENS[(i as usize) % TOKENS.len()].to_owned())
        .collect();
    for s in input.raw_active.into_iter().take(4) {
        active_states.push(s);
    }

    let mut history = HashMap::new();
    for (k, v) in input.history_pairs.into_iter().take(8) {
        history.insert(
            TOKENS[(k as usize) % TOKENS.len()].to_owned(),
            TOKENS[(v as usize) % TOKENS.len()].to_owned(),
        );
    }

    let mut deep_history = HashMap::new();
    for (k, vs) in input.deep_history_pairs.into_iter().take(8) {
        deep_history.insert(
            TOKENS[(k as usize) % TOKENS.len()].to_owned(),
            vs.into_iter()
                .take(6)
                .map(|v| TOKENS[(v as usize) % TOKENS.len()].to_owned())
                .collect(),
        );
    }

    let context = match input.context_kind % 5 {
        0 => Value::Null,
        1 => json!(42),
        2 => json!("bad"),
        3 => json!({"c": 1}),
        _ => json!([1, 2]),
    };

    let status = match input.status_kind % 4 {
        0 => MachineStatus::Running,
        1 => MachineStatus::Done,
        2 => MachineStatus::Stopped,
        _ => MachineStatus::Error,
    };

    let snapshot = EngineSnapshot {
        active_states,
        history,
        deep_history,
        context,
        status,
        output: Value::Null,
        error: None,
    };

    if engine.rehydrate(&snapshot, &host).is_ok() {
        assert_valid_configuration(&engine);
        for ev_idx in input.follow_up_events.into_iter().take(16) {
            let ev = EVENTS[(ev_idx as usize) % EVENTS.len()];
            if engine
                .step(&EngineEvent::external(ev, Value::Null), &host)
                .is_err()
            {
                break;
            }
            assert_valid_configuration(&engine);
            clock.advance_ms(25.0);
            while let Some(timer_ev) = engine.pop_due_timer(clock.now_ms()) {
                if engine.step(&timer_ev, &host).is_err() {
                    break;
                }
                assert_valid_configuration(&engine);
            }
        }
    }
});
