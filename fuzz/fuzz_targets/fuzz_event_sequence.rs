#![no_main]

use std::collections::HashSet;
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
    Engine, EngineClock, EngineEvent, EngineHost, IrGraph, MachineStatus, SimulatedClock,
};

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
    "RESET_INT",
    "UNKNOWN",
];

#[derive(Debug, Arbitrary)]
enum FuzzOp {
    Event(u8),
    AdvanceMs(u8),
    CompleteInvoke(bool),
    RehydrateRoundTrip,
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
                on: vec![
                    tr("PAUSE", "paused"),
                    tr("GO_PAR", "par"),
                    tr("RESET_INT", "work"),
                ],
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
        id: "fuzz_seq".into(),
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

fuzz_target!(|ops: Vec<FuzzOp>| {
    let ir = build_machine();
    let graph = Arc::new(IrGraph::from_ir(&ir));
    let clock = Arc::new(SimulatedClock::new());
    let mut engine = Engine::new(graph.clone(), clock.clone());
    let host = NoopHost;

    let Ok((_, fx)) = engine.start(&host) else {
        return;
    };
    assert_valid_configuration(&engine);
    let mut pending_invokes = fx.start_invokes;

    for op in ops.into_iter().take(64) {
        if engine.status() != MachineStatus::Running {
            break;
        }
        match op {
            FuzzOp::Event(idx) => {
                let ev = EVENTS[(idx as usize) % EVENTS.len()];
                let Ok((_, step_fx)) = engine.step(&EngineEvent::external(ev, Value::Null), &host)
                else {
                    break;
                };
                pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                pending_invokes.extend(step_fx.start_invokes);
                assert_valid_configuration(&engine);
            }
            FuzzOp::AdvanceMs(ms) => {
                clock.advance_ms(f64::from(ms));
                while let Some(timer_ev) = engine.pop_due_timer(clock.now_ms()) {
                    let Ok((_, step_fx)) = engine.step(&timer_ev, &host) else {
                        break;
                    };
                    pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                    pending_invokes.extend(step_fx.start_invokes);
                    assert_valid_configuration(&engine);
                }
            }
            FuzzOp::CompleteInvoke(fail) => {
                if let Some(spec) = pending_invokes.pop() {
                    let ev = if fail {
                        EngineEvent::error_actor(
                            spec.owner_node,
                            spec.ordinal,
                            &spec.invoke_id,
                            "err".into(),
                        )
                        .with_invoke_token(spec.token)
                    } else {
                        EngineEvent::done_actor(
                            spec.owner_node,
                            spec.ordinal,
                            &spec.invoke_id,
                            json!({"ok": true}),
                        )
                        .with_invoke_token(spec.token)
                    };
                    let Ok((_, step_fx)) = engine.step(&ev, &host) else {
                        break;
                    };
                    pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                    pending_invokes.extend(step_fx.start_invokes);
                    assert_valid_configuration(&engine);
                }
            }
            FuzzOp::RehydrateRoundTrip => {
                let snap = engine.snapshot();
                let mut fresh = Engine::new(graph.clone(), clock.clone());
                let Ok((_, reh_fx)) = fresh.rehydrate(&snap, &host) else {
                    break;
                };
                assert_valid_configuration(&fresh);
                engine = fresh;
                pending_invokes = reh_fx.start_invokes;
            }
        }
    }
});
