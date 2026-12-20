//! `proptest` fuzzing suite modeled on `floodfx/gstate/fuzz_test.go`.
//!
//! 1. `fuzz_rehydrate_arbitrary_snapshots`: arbitrary/empty/partial/unknown/conflicting/duplicate
//!    `EngineSnapshot` inputs never panic, always normalize to a valid Harel configuration, and
//!    survive subsequent events cleanly.
//! 2. `fuzz_engine_step_sequences_preserve_invariants` & `fuzz_sync_async_parity`: arbitrary
//!    sequences of external events, virtual clock `after` ticks, and invoke completions/errors
//!    maintain configuration invariants on every step AND produce identical
//!    states/status/history/context/output on `StarnessSyncRunner` and `StarnessActor`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use indexmap::IndexMap;
use proptest::prelude::*;
use serde_json::{Value, json};
use starness_ir::{
    ActionDef, ActiveStateBody, AfterDef, DelayRef, EffectSpec, FinalOutput, InvokeDef, MachineDef,
    MachineSchema, MachineSpans, OutcomeDef, SendTarget, StateId, StateKind, StateNodeDef,
    TransitionDef, TransitionKind, ValueExpr,
};
use starness_runtime::engine::{
    Engine, EngineClock, EngineEvent, EngineHost, EngineLifecycle, EngineSnapshot, IrGraph,
    MachineStatus, SimulatedClock, StopReason,
};
use starness_runtime::{ChartRuntimeError, HostCallbacks, StarnessActor, StarnessSyncRunner};
use starness_starlark::{AstScan, CompiledChart, TypeRegistry, compile_starlark_str};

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

fn node(kind: StateKind) -> StateNodeDef {
    StateNodeDef {
        kind,
        tags: vec![],
        meta: None,
        description: None,
        span: None,
    }
}

fn atomic(
    on: Vec<TransitionDef>,
    always: Vec<OutcomeDef>,
    after: Vec<AfterDef>,
    invoke: Vec<InvokeDef>,
) -> StateNodeDef {
    node(StateKind::Atomic(ActiveStateBody {
        entry: vec![ActionDef::Named("noop_entry".into())],
        exit: vec![ActionDef::Named("noop_exit".into())],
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
        entry: vec![],
        exit: vec![],
        output,
    })
}

fn tr(event: &str, target: &str) -> TransitionDef {
    TransitionDef {
        event: event.to_owned(),
        kind: TransitionKind::Transition {
            targets: vec![StateId::new(target)],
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
        targets: vec![StateId::new(target)],
        guard: None,
        actions: vec![],
        assign: None,
        reenter: false,
        description: None,
        span: None,
    }
}

fn build_fuzz_ir() -> MachineDef {
    let mut r1_states = IndexMap::new();
    r1_states.insert(
        StateId::new("r1_a"),
        atomic(
            vec![
                tr("R1_NEXT", "r1_b"),
                TransitionDef {
                    event: "GUARDED".into(),
                    kind: TransitionKind::Forbid,
                    description: None,
                    span: None,
                },
            ],
            vec![],
            vec![AfterDef {
                delay: DelayRef::FixedMs(20),
                outcomes: vec![outcome("r1_b")],
                span: None,
            }],
            vec![InvokeDef {
                id: Some("r1_job".into()),
                effect: EffectSpec::Custom {
                    service: "r1_job".into(),
                    input: ValueExpr::null(),
                },
                on_done: vec![outcome("r1_done")],
                on_error: vec![outcome("r1_b")],
                auto_forward: false,
                branch_name: None,
                span: None,
            }],
        ),
    );
    r1_states.insert(
        StateId::new("r1_b"),
        atomic(vec![tr("R1_FIN", "r1_done")], vec![], vec![], vec![]),
    );
    r1_states.insert(StateId::new("r1_done"), final_node(None));

    let mut r2_states = IndexMap::new();
    r2_states.insert(
        StateId::new("r2_a"),
        atomic(vec![tr("R2_FIN", "r2_done")], vec![], vec![], vec![]),
    );
    r2_states.insert(StateId::new("r2_done"), final_node(None));

    let mut regions = IndexMap::new();
    regions.insert(StateId::new("r1"), compound("r1_a", r1_states, Default::default(), vec![]));
    regions.insert(StateId::new("r2"), compound("r2_a", r2_states, Default::default(), vec![]));

    let mut inner_states = IndexMap::new();
    inner_states.insert(
        StateId::new("inner_a"),
        atomic(vec![tr("IN_NEXT", "inner_b")], vec![], vec![], vec![]),
    );
    inner_states.insert(
        StateId::new("inner_b"),
        atomic(vec![tr("IN_BACK", "inner_a")], vec![], vec![], vec![]),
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
        compound("inner_a", inner_states, Default::default(), vec![]),
    );
    work_states.insert(
        StateId::new("hop"),
        atomic(vec![], vec![outcome("inner")], vec![], vec![]),
    );

    let mut states = IndexMap::new();
    states.insert(
        StateId::new("work"),
        compound(
            "inner",
            work_states,
            ActiveStateBody {
                on: vec![tr("PAUSE", "paused"), tr("GO_PAR", "par")],
                ..Default::default()
            },
            vec![],
        ),
    );
    states.insert(
        StateId::new("par"),
        parallel(
            regions,
            ActiveStateBody {
                on: vec![tr("GUARDED", "paused"), tr("BACK_WORK", "work")],
                ..Default::default()
            },
            vec![outcome("done")],
        ),
    );
    states.insert(
        StateId::new("paused"),
        atomic(
            vec![tr("RESUME_S", "work_h"), tr("RESUME_D", "work_dh"), tr("FINISH", "done")],
            vec![],
            vec![],
            vec![],
        ),
    );
    states.insert(
        StateId::new("done"),
        final_node(Some(FinalOutput::Static(json!({"done": true})))),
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

const ALL_STATE_TOKENS: &[&str] = &[
    "",
    "nonexistent",
    "fuzz.work.inner.inner_b",
    "work",
    "work.inner",
    "work.inner.inner_a",
    "work.inner.inner_b",
    "work.work_h",
    "work.work_dh",
    "work.hop",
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

const FUZZ_EVENTS: &[&str] = &[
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

fn arb_context() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        Just(json!(42)),
        Just(json!("not_an_object")),
        Just(json!([1, 2, 3])),
        Just(json!({"c": 7})),
        Just(json!({"extra": true})),
    ]
}

fn arb_lifecycle() -> impl Strategy<Value = EngineLifecycle> {
    prop_oneof![
        Just(EngineLifecycle::Running),
        Just(EngineLifecycle::Done { output: Value::Null }),
        Just(EngineLifecycle::Stopped {
            reason: StopReason::Cancelled,
        }),
        Just(EngineLifecycle::Failed {
            error: "boom".to_owned(),
        }),
    ]
}

fn arb_history() -> impl Strategy<Value = HashMap<String, String>> {
    prop::collection::hash_map(
        prop::sample::select(ALL_STATE_TOKENS).prop_map(str::to_owned),
        prop::sample::select(ALL_STATE_TOKENS).prop_map(str::to_owned),
        0..6,
    )
}

fn arb_deep_history() -> impl Strategy<Value = HashMap<String, Vec<String>>> {
    prop::collection::hash_map(
        prop::sample::select(ALL_STATE_TOKENS).prop_map(str::to_owned),
        prop::collection::vec(prop::sample::select(ALL_STATE_TOKENS).prop_map(str::to_owned), 0..4),
        0..4,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn fuzz_rehydrate_arbitrary_snapshots(
        active_states in prop::collection::vec(prop::sample::select(ALL_STATE_TOKENS).prop_map(str::to_owned), 0..8),
        history in arb_history(),
        deep_history in arb_deep_history(),
        context in arb_context(),
        lifecycle in arb_lifecycle(),
        follow_up in prop::collection::vec(prop::sample::select(FUZZ_EVENTS), 0..8),
    ) {
        let ir = build_fuzz_ir();
        let graph = Arc::new(IrGraph::from_ir(&ir));
        let clock = Arc::new(SimulatedClock::new());
        let mut engine = Engine::new(graph, clock.clone());
        let host = NoopHost;

        let snapshot = EngineSnapshot {
            active_states,
            history,
            deep_history,
            context,
            lifecycle,
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
        };
        engine.rehydrate(&snapshot, &host).expect("rehydrate must never error on fuzz machine");
        assert_valid_configuration(&engine);

        for ev_name in follow_up {
            engine.step(&EngineEvent::external(ev_name, Value::Null), &host).unwrap();
            assert_valid_configuration(&engine);
            clock.advance_ms(25.0);
            while let Some(timer_ev) = engine.pop_due_timer(clock.now_ms()) {
                engine.step(&timer_ev, &host).unwrap();
                assert_valid_configuration(&engine);
            }
        }
    }
}

#[derive(Debug, Clone)]
enum StepOp {
    Event(&'static str),
    AdvanceMs(u64),
    ToggleInvokeFail(bool),
}

fn arb_step_op() -> impl Strategy<Value = StepOp> {
    prop_oneof![
        prop::sample::select(FUZZ_EVENTS).prop_map(StepOp::Event),
        prop::sample::select(&[0u64, 5, 25][..]).prop_map(StepOp::AdvanceMs),
        any::<bool>().prop_map(StepOp::ToggleInvokeFail),
    ]
}

const PARITY_EVENTS: &[&str] = &[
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
    "RUN_JOB",
    "UNKNOWN",
];

fn arb_parity_op() -> impl Strategy<Value = StepOp> {
    prop_oneof![
        4 => prop::sample::select(PARITY_EVENTS).prop_map(StepOp::Event),
        1 => any::<bool>().prop_map(StepOp::ToggleInvokeFail),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn fuzz_engine_step_sequences_preserve_invariants(
        ops in prop::collection::vec(arb_step_op(), 1..20),
    ) {
        let ir = build_fuzz_ir();
        let graph = Arc::new(IrGraph::from_ir(&ir));
        let clock = Arc::new(SimulatedClock::new());
        let mut engine = Engine::new(graph, clock.clone());
        let host = NoopHost;

        let (_, fx) = engine.start(&host).unwrap();
        assert_valid_configuration(&engine);
        let mut pending_invokes = fx.start_invokes;

        for op in ops {
            match op {
                StepOp::Event(name) => {
                    let (_, step_fx) = engine.step(&EngineEvent::external(name, Value::Null), &host).unwrap();
                    pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                    pending_invokes.extend(step_fx.start_invokes);
                    assert_valid_configuration(&engine);
                }
                StepOp::AdvanceMs(ms) => {
                    clock.advance_ms(ms as f64);
                    while let Some(timer_ev) = engine.pop_due_timer(clock.now_ms()) {
                        let (_, step_fx) = engine.step(&timer_ev, &host).unwrap();
                        pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                        pending_invokes.extend(step_fx.start_invokes);
                        assert_valid_configuration(&engine);
                    }
                }
                StepOp::ToggleInvokeFail(fail) => {
                    if let Some(spec) = pending_invokes.pop() {
                        let ev = if fail {
                            EngineEvent::error_actor(spec.owner_node, spec.ordinal, &spec.invoke_id, "err".into())
                                .with_invoke_token(spec.token)
                        } else {
                            EngineEvent::done_actor(spec.owner_node, spec.ordinal, &spec.invoke_id, json!({"ok": true}))
                                .with_invoke_token(spec.token)
                        };
                        let (_, step_fx) = engine.step(&ev, &host).unwrap();
                        pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                        pending_invokes.extend(step_fx.start_invokes);
                        assert_valid_configuration(&engine);
                    }
                }
            }
        }
    }

    #[test]
    fn fuzz_sync_async_parity(
        ops in prop::collection::vec(arb_parity_op(), 1..18),
    ) {
        let src = r#"
Ctx = record(count = field(int, 0), last = field(str, ""))
S = state_space(
    "work", "work_h", "work_dh", "inner", "inner_a", "inner_b",
    "par", "r1", "r1_a", "r1_b", "r1_done", "r2", "r2_a", "r2_done",
    "job_wait", "paused", "done",
)
chart = statechart(
    id = "parity",
    initial = S.work,
    context = Ctx(),
    states = {
        S.work: compound_state(
            initial = S.inner,
            on = [
                transition(event = "PAUSE", target = S.paused),
                transition(event = "GO_PAR", target = S.par),
                transition(event = "RUN_JOB", target = S.job_wait),
            ],
            states = {
                S.work_h: shallow_history(target = S.inner),
                S.work_dh: deep_history(target = S.inner),
                S.inner: compound_state(
                    initial = S.inner_a,
                    states = {
                        S.inner_a: state(
                            on = [
                                transition(
                                    event = "IN_NEXT",
                                    target = S.inner_b,
                                    assign = lambda ctx, _ev: update(ctx, count = ctx.count + 1, last = "b"),
                                ),
                            ],
                        ),
                        S.inner_b: state(
                            on = [
                                transition(
                                    event = "IN_BACK",
                                    target = S.inner_a,
                                    assign = lambda ctx, _ev: update(ctx, count = ctx.count + 1, last = "a"),
                                ),
                            ],
                        ),
                    },
                ),
            },
        ),
        S.job_wait: state(
            invoke = invoke(
                src = "JOB",
                on_done = outcome(
                    target = S.work,
                    assign = lambda ctx, _ev: update(ctx, count = ctx.count + 10, last = "job_ok"),
                ),
                on_error = outcome(
                    target = S.paused,
                    assign = lambda ctx, _ev: update(ctx, count = ctx.count + 100, last = "job_err"),
                ),
            ),
        ),
        S.par: parallel_state(
            on = [
                transition(event = "GUARDED", target = S.paused),
                transition(event = "BACK_WORK", target = S.work),
            ],
            on_done = S.done,
            states = {
                S.r1: compound_state(
                    initial = S.r1_a,
                    states = {
                        S.r1_a: state(
                            on = [
                                forbid(event = "GUARDED"),
                                transition(event = "R1_NEXT", target = S.r1_b),
                            ],
                        ),
                        S.r1_b: state(
                            on = [transition(event = "R1_FIN", target = S.r1_done)],
                        ),
                        S.r1_done: final_state(),
                    },
                ),
                S.r2: compound_state(
                    initial = S.r2_a,
                    states = {
                        S.r2_a: state(
                            on = [transition(event = "R2_FIN", target = S.r2_done)],
                        ),
                        S.r2_done: final_state(),
                    },
                ),
            },
        ),
        S.paused: state(
            on = [
                transition(event = "RESUME_S", target = S.work_h),
                transition(event = "RESUME_D", target = S.work_dh),
                transition(event = "FINISH", target = S.done),
            ],
        ),
        S.done: final_state(output = lambda ctx: {"count": ctx.count, "last": ctx.last}),
    },
)
"#;
        let chart = compile_starlark_str("parity.star", src, None).expect("compile");

        let sync_fail = Arc::new(AtomicBool::new(false));
        let async_fail = Arc::new(AtomicBool::new(false));
        let sf = Arc::clone(&sync_fail);
        let af = Arc::clone(&async_fail);

        let sync_cb = HostCallbacks::new().on_sync_service("JOB", move |_exec, _ctx, _inp| {
            if sf.load(Ordering::SeqCst) {
                anyhow::bail!("job boom")
            } else {
                Ok(json!({"ok": true}))
            }
        });
        let async_cb = HostCallbacks::new().on_async_service("JOB", move |_exec, _ctx, _inp| {
            let f = af.load(Ordering::SeqCst);
            async move {
                if f {
                    anyhow::bail!("job boom")
                } else {
                    Ok(json!({"ok": true}))
                }
            }
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async move {
            let mut runner = StarnessSyncRunner::start(&chart, sync_cb).expect("start sync");
            let actor = StarnessActor::spawn(&chart, async_cb).expect("spawn async");

            for op in ops {
                match op {
                    StepOp::ToggleInvokeFail(b) => {
                        sync_fail.store(b, Ordering::SeqCst);
                        async_fail.store(b, Ordering::SeqCst);
                    }
                    StepOp::Event(name) => {
                        runner.send(name).unwrap();
                        actor.send(name).await.unwrap();
                        let mut rx = actor.subscribe();
                        while rx.borrow().in_flight_invokes > 0 && rx.borrow().status() == MachineStatus::Running {
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                    }
                    StepOp::AdvanceMs(_) => unreachable!(),
                }
                let sync_snap = runner.snapshot();
                let async_snap = actor.snapshot().await.unwrap();
                prop_assert_eq!(&sync_snap.active_states, &async_snap.active_states);
                prop_assert_eq!(sync_snap.status(), async_snap.status());
                prop_assert_eq!(&sync_snap.history, &async_snap.history);
                prop_assert_eq!(&sync_snap.deep_history, &async_snap.deep_history);
                prop_assert_eq!(&sync_snap.context, &async_snap.context);
                prop_assert_eq!(sync_snap.output(), async_snap.output());
            }
            actor.stop().await;
            Ok(())
        }).unwrap();
    }
}

// ============================================================================
// Structural Topology Generator (`arb_machine_def`) + Random-Topology Fuzzing
// ============================================================================

const TOPO_EVENTS: &[&str] = &["E0", "E1", "E2", "E3", "E4", "E5"];

#[derive(Debug, Clone)]
enum NodeTemplate {
    Atomic {
        has_after: bool,
        has_invoke: bool,
        forbid_idx: Option<usize>,
    },
    Compound {
        children: Vec<NodeTemplate>,
        add_history: Option<bool>, // Some(deep)
        add_final: bool,
    },
    Parallel {
        regions: Vec<NodeTemplate>, // each is a Compound
    },
}

fn arb_atomic_template(include_after: bool) -> impl Strategy<Value = NodeTemplate> {
    (
        if include_after {
            any::<bool>().boxed()
        } else {
            Just(false).boxed()
        },
        any::<bool>(),
        prop::option::of(0..TOPO_EVENTS.len()),
    )
        .prop_map(|(has_after, has_invoke, forbid_idx)| NodeTemplate::Atomic {
            has_after,
            has_invoke,
            forbid_idx,
        })
}

fn arb_node_template(depth: u32, include_after: bool) -> BoxedStrategy<NodeTemplate> {
    if depth == 0 {
        return arb_atomic_template(include_after).boxed();
    }
    prop_oneof![
        3 => arb_atomic_template(include_after),
        2 => (
            prop::collection::vec(arb_node_template(depth - 1, include_after), 2..=3),
            prop::option::of(any::<bool>()),
            any::<bool>(),
        ).prop_map(|(children, add_history, add_final)| NodeTemplate::Compound {
            children,
            add_history,
            add_final,
        }),
        1 => prop::collection::vec(
            (
                prop::collection::vec(arb_node_template(depth - 1, include_after), 2..=2),
                any::<bool>(),
            ).prop_map(|(children, add_final)| NodeTemplate::Compound {
                children,
                add_history: None,
                add_final,
            }),
            2..=2,
        ).prop_map(|regions| NodeTemplate::Parallel { regions }),
    ]
    .boxed()
}

#[derive(Debug, Clone)]
struct TopoSpec {
    roots: Vec<NodeTemplate>,
    extra_edges: Vec<(usize, usize, Option<usize>, bool)>, // (src_idx, ev_idx, target_idx, reenter)
    always_edges: Vec<(usize, usize)>,                     // (src_idx, target_idx > src_idx)
    on_done_targets: Vec<(usize, Option<usize>)>,          // (node_idx, target_idx)
}

fn arb_topo_spec(include_after: bool) -> impl Strategy<Value = TopoSpec> {
    (
        prop::collection::vec(arb_node_template(2, include_after), 2..=4),
        prop::collection::vec(
            (
                0usize..40,
                0usize..TOPO_EVENTS.len(),
                prop::option::of(0usize..40),
                any::<bool>(),
            ),
            4..=16,
        ),
        prop::collection::vec((0usize..40, 0usize..40), 0..=3),
        prop::collection::vec((0usize..40, prop::option::of(0usize..40)), 0..=6),
    )
        .prop_map(|(roots, extra_edges, always_edges, on_done_targets)| TopoSpec {
            roots,
            extra_edges,
            always_edges,
            on_done_targets,
        })
}

fn build_machine_from_spec(spec: &TopoSpec, acyclic_invokes: bool) -> MachineDef {
    fn instantiate(
        tmpl: &NodeTemplate,
        next_id: &mut usize,
        all_ids: &mut Vec<StateId>,
        non_final_ids: &mut Vec<StateId>,
    ) -> (StateId, StateNodeDef) {
        let id = StateId::new(format!("s{}", *next_id));
        *next_id += 1;
        all_ids.push(id.clone());
        non_final_ids.push(id.clone());

        match tmpl {
            NodeTemplate::Atomic {
                has_after,
                has_invoke,
                forbid_idx,
            } => {
                let mut on = Vec::new();
                if let Some(fi) = forbid_idx {
                    on.push(TransitionDef {
                        event: TOPO_EVENTS[*fi].to_owned(),
                        kind: TransitionKind::Forbid,
                        description: None,
                        span: None,
                    });
                }
                let after = if *has_after {
                    vec![AfterDef {
                        delay: DelayRef::FixedMs(15),
                        outcomes: vec![],
                        span: None,
                    }]
                } else {
                    vec![]
                };
                let invoke = if *has_invoke {
                    vec![InvokeDef {
                        id: Some(format!("inv_{id}")),
                        effect: EffectSpec::Custom {
                            service: "SVC".into(),
                            input: ValueExpr::null(),
                        },
                        on_done: vec![],
                        on_error: vec![],
                        auto_forward: false,
                        branch_name: None,
                        span: None,
                    }]
                } else {
                    vec![]
                };
                (
                    id,
                    node(StateKind::Atomic(ActiveStateBody {
                        entry: vec![],
                        exit: vec![],
                        on,
                        always: vec![],
                        after,
                        invoke,
                    })),
                )
            }
            NodeTemplate::Compound {
                children,
                add_history,
                add_final,
            } => {
                let mut child_map = IndexMap::new();
                let mut child_order = Vec::new();
                for ch in children {
                    let (cid, cnode) = instantiate(ch, next_id, all_ids, non_final_ids);
                    child_order.push(cid.clone());
                    child_map.insert(cid, cnode);
                }
                let initial = child_order[0].clone();

                let mut extra_targets = Vec::new();
                if let Some(deep) = add_history {
                    let hid = StateId::new(format!("s{}", *next_id));
                    *next_id += 1;
                    all_ids.push(hid.clone());
                    let default_target = child_order.last().cloned();
                    child_map.insert(
                        hid.clone(),
                        node(StateKind::History {
                            deep: *deep,
                            default_target,
                        }),
                    );
                    extra_targets.push(hid);
                }
                if *add_final {
                    let fid = StateId::new(format!("s{}", *next_id));
                    *next_id += 1;
                    all_ids.push(fid.clone());
                    child_map.insert(fid.clone(), final_node(Some(FinalOutput::Static(json!(1)))));
                    extra_targets.push(fid);
                }

                // Wire a reachability backbone among compound children.
                for idx in 0..child_order.len() {
                    let cur = &child_order[idx];
                    let next = &child_order[(idx + 1) % child_order.len()];
                    if let Some(body) = child_map.get_mut(cur).and_then(StateNodeDef::body_mut) {
                        body.on.push(tr(TOPO_EVENTS[idx % TOPO_EVENTS.len()], next.as_str()));
                    }
                }
                for (i, target) in extra_targets.iter().enumerate() {
                    if let Some(body) = child_map
                        .get_mut(&initial)
                        .and_then(StateNodeDef::body_mut)
                    {
                        body.on.push(tr(
                            TOPO_EVENTS[(i + 3) % TOPO_EVENTS.len()],
                            target.as_str(),
                        ));
                    }
                }

                (
                    id,
                    compound(
                        initial.as_str(),
                        child_map,
                        ActiveStateBody::default(),
                        vec![],
                    ),
                )
            }
            NodeTemplate::Parallel { regions } => {
                let mut region_map = IndexMap::new();
                for r in regions {
                    let (rid, rnode) = instantiate(r, next_id, all_ids, non_final_ids);
                    region_map.insert(rid, rnode);
                }
                (id, parallel(region_map, ActiveStateBody::default(), vec![]))
            }
        }
    }

    let mut next_id = 0usize;
    let mut all_ids = Vec::new();
    let mut non_final_ids = Vec::new();
    let mut root_states = IndexMap::new();
    let mut root_order = Vec::new();

    for tmpl in &spec.roots {
        let (id, st) = instantiate(tmpl, &mut next_id, &mut all_ids, &mut non_final_ids);
        root_order.push(id.clone());
        root_states.insert(id, st);
    }

    let done_id = StateId::new(format!("s{next_id}"));
    all_ids.push(done_id.clone());
    root_states.insert(
        done_id.clone(),
        final_node(Some(FinalOutput::Static(json!({"ok": true})))),
    );

    // Wire root-level reachability backbone.
    for idx in 0..root_order.len() {
        let cur = &root_order[idx];
        let next = &root_order[(idx + 1) % root_order.len()];
        if let Some(body) = root_states.get_mut(cur).and_then(StateNodeDef::body_mut) {
            body.on
                .push(tr(TOPO_EVENTS[(idx + 1) % TOPO_EVENTS.len()], next.as_str()));
        }
    }
    if let Some(body) = root_states
        .get_mut(&root_order[0])
        .and_then(StateNodeDef::body_mut)
    {
        body.on.push(tr("E5", done_id.as_str()));
    }

    fn visit_mut<F: FnMut(&StateId, &mut StateNodeDef)>(
        states: &mut IndexMap<StateId, StateNodeDef>,
        f: &mut F,
    ) {
        for (id, node) in states.iter_mut() {
            f(id, node);
            if let Some(children) = node.children_mut() {
                visit_mut(children, f);
            }
        }
    }

    // Overlay strictly forward `always` edges (acyclic by index).
    for &(src_raw, tgt_raw) in &spec.always_edges {
        let a = src_raw % all_ids.len();
        let b = tgt_raw % all_ids.len();
        if a < b {
            let src_id = &all_ids[a];
            let tgt_id = &all_ids[b];
            visit_mut(&mut root_states, &mut |id, st| {
                if id == src_id
                    && matches!(st.kind, StateKind::Atomic(_))
                    && let Some(body) = st.body_mut()
                    && body.always.is_empty()
                {
                    body.always.push(outcome(tgt_id.as_str()));
                }
            });
        }
    }

    // Collect safe top-level targets (root-level Atomic with no invoke/always, plus root Final)
    // AFTER `always` edges are overlaid so acyclic parity invokes always terminate cleanly.
    let mut safe_invoke_targets: Vec<StateId> = vec![done_id.clone()];
    for (id, st) in &root_states {
        if let StateKind::Atomic(body) = &st.kind
            && body.invoke.is_empty()
            && body.always.is_empty()
        {
            safe_invoke_targets.push(id.clone());
        }
    }

    // Populate `after` and `invoke` outcomes with valid targets.
    let all_ids_snapshot = all_ids.clone();
    let mut fill_idx = 0usize;
    visit_mut(&mut root_states, &mut |id, st| {
        let my_pos = all_ids_snapshot
            .iter()
            .position(|x| x == id)
            .unwrap_or(0);
        if let Some(body) = st.body_mut() {
            for aft in &mut body.after {
                let target = &all_ids_snapshot[fill_idx % all_ids_snapshot.len()];
                fill_idx += 1;
                aft.outcomes.push(outcome(target.as_str()));
            }
            for inv in &mut body.invoke {
                let (t_ok, t_err) = if acyclic_invokes {
                    let ok = &safe_invoke_targets[fill_idx % safe_invoke_targets.len()];
                    let err = &safe_invoke_targets[(fill_idx + 1) % safe_invoke_targets.len()];
                    (ok, err)
                } else {
                    let tail_start = (my_pos + 1).min(all_ids_snapshot.len() - 1);
                    let tail_len = all_ids_snapshot.len() - tail_start;
                    (
                        &all_ids_snapshot[tail_start + (fill_idx % tail_len)],
                        &all_ids_snapshot[tail_start + ((fill_idx + 1) % tail_len)],
                    )
                };
                fill_idx += 2;
                inv.on_done.push(outcome(t_ok.as_str()));
                inv.on_error.push(outcome(t_err.as_str()));
            }
        }
    });

    // Overlay random extra `on` transitions (including self-transitions, reenter, targetless, cross-boundary).
    for &(src_raw, ev_idx, tgt_raw, reenter) in &spec.extra_edges {
        let src_id = &non_final_ids[src_raw % non_final_ids.len()];
        let target = tgt_raw.map(|ti| all_ids[ti % all_ids.len()].clone());
        let ev = TOPO_EVENTS[ev_idx % TOPO_EVENTS.len()];
        visit_mut(&mut root_states, &mut |id, st| {
            if id == src_id
                && let Some(body) = st.body_mut()
            {
                body.on.push(TransitionDef {
                    event: ev.to_owned(),
                    kind: TransitionKind::Transition {
                        targets: target.clone().into_iter().collect(),
                        guard: None,
                        actions: vec![],
                        assign: None,
                        reenter,
                    },
                    description: None,
                    span: None,
                });
            }
        });
    }

    // Overlay `on_done` outcomes on Compound and Parallel nodes.
    for &(node_raw, tgt_raw) in &spec.on_done_targets {
        let nid = &non_final_ids[node_raw % non_final_ids.len()];
        let tgt = tgt_raw.map(|ti| all_ids[ti % all_ids.len()].clone());
        visit_mut(&mut root_states, &mut |id, st| {
            if id == nid {
                match &mut st.kind {
                    StateKind::Compound { on_done, .. } | StateKind::Parallel { on_done, .. }
                        if on_done.is_empty() =>
                    {
                        on_done.push(OutcomeDef {
                            targets: tgt.clone().into_iter().collect(),
                            guard: None,
                            actions: vec![],
                            assign: None,
                            reenter: false,
                            description: None,
                            span: None,
                        });
                    }
                    _ => {}
                }
            }
        });
    }

    let ir = MachineDef {
        id: "topo".into(),
        initial: root_order[0].clone(),
        context: json!({}),
        states: root_states,
        output: None,
        description: None,
        budget: None,
        schema: MachineSchema::default(),
        span: None,
        spans: MachineSpans::default(),
    };
    ir.validate()
        .expect("generated random topology MachineDef must pass validate()");
    ir
}

fn arb_machine_def(include_after: bool, acyclic_invokes: bool) -> impl Strategy<Value = MachineDef> {
    arb_topo_spec(include_after).prop_map(move |spec| build_machine_from_spec(&spec, acyclic_invokes))
}

#[derive(Debug, Clone)]
enum TopoOp {
    Event(usize),
    AdvanceMs(u64),
    CompleteInvoke(bool),
    RoundTripRehydrate,
}

fn arb_topo_op() -> impl Strategy<Value = TopoOp> {
    prop_oneof![
        5 => (0usize..TOPO_EVENTS.len()).prop_map(TopoOp::Event),
        2 => prop::sample::select(&[5u64, 20][..]).prop_map(TopoOp::AdvanceMs),
        2 => any::<bool>().prop_map(TopoOp::CompleteInvoke),
        1 => Just(TopoOp::RoundTripRehydrate),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn fuzz_random_topologies_preserve_invariants_and_rehydrate(
        ir in arb_machine_def(true, false),
        ops in prop::collection::vec(arb_topo_op(), 1..20),
    ) {
        let graph = Arc::new(IrGraph::from_ir(&ir));
        let clock = Arc::new(SimulatedClock::new());
        let mut engine = Engine::new(graph.clone(), clock.clone());
        let host = NoopHost;

        let Ok((_, fx)) = engine.start(&host) else {
            // Bounded microstep exhaustion is a valid error mode on cyclic random topologies.
            return Ok(());
        };
        assert_valid_configuration(&engine);
        let mut pending_invokes = fx.start_invokes;

        for op in ops {
            if engine.status() != MachineStatus::Running {
                break;
            }
            match op {
                TopoOp::Event(ei) => {
                    let ev = EngineEvent::external(TOPO_EVENTS[ei % TOPO_EVENTS.len()], Value::Null);
                    let Ok((_, step_fx)) = engine.step(&ev, &host) else {
                        break;
                    };
                    pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                    pending_invokes.extend(step_fx.start_invokes);
                    assert_valid_configuration(&engine);
                }
                TopoOp::AdvanceMs(ms) => {
                    clock.advance_ms(ms as f64);
                    while let Some(timer_ev) = engine.pop_due_timer(clock.now_ms()) {
                        let Ok((_, step_fx)) = engine.step(&timer_ev, &host) else {
                            break;
                        };
                        pending_invokes.retain(|s| !step_fx.cancel_invokes.contains(&s.token));
                        pending_invokes.extend(step_fx.start_invokes);
                        assert_valid_configuration(&engine);
                    }
                }
                TopoOp::CompleteInvoke(fail) => {
                    if let Some(spec) = pending_invokes.pop() {
                        let ev = if fail {
                            EngineEvent::error_actor(spec.owner_node, spec.ordinal, &spec.invoke_id, "err".into())
                                .with_invoke_token(spec.token)
                        } else {
                            EngineEvent::done_actor(spec.owner_node, spec.ordinal, &spec.invoke_id, json!({}))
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
                TopoOp::RoundTripRehydrate => {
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
    }

    #[test]
    fn fuzz_random_topologies_sync_async_parity(
        ir in arb_machine_def(false, true),
        ops in prop::collection::vec((0usize..TOPO_EVENTS.len(), any::<bool>()), 1..12),
    ) {
        let chart = CompiledChart {
            ir,
            callables: Vec::new(),
            tools: Vec::new(),
            child_charts: Vec::new(),
            child_charts_by_id: HashMap::new(),
            type_registry: TypeRegistry::default(),
            context_record_type: None,
            input_record_type: None,
            context_init_callable: None,
            ast_scan: AstScan::default(),
            loaded_sources: HashMap::new(),
        };

        let sync_fail = Arc::new(AtomicBool::new(false));
        let async_fail = Arc::new(AtomicBool::new(false));
        let sf = Arc::clone(&sync_fail);
        let af = Arc::clone(&async_fail);

        let sync_cb = HostCallbacks::new().on_sync_service("SVC", move |_exec, _ctx, _inp| {
            if sf.load(Ordering::SeqCst) {
                anyhow::bail!("svc err")
            } else {
                Ok(json!({"ok": true}))
            }
        });
        let async_cb = HostCallbacks::new().on_async_service("SVC", move |_exec, _ctx, _inp| {
            let f = af.load(Ordering::SeqCst);
            async move {
                if f {
                    anyhow::bail!("svc err")
                } else {
                    Ok(json!({"ok": true}))
                }
            }
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async move {
            let sync_res = StarnessSyncRunner::start(&chart, sync_cb);
            let async_res = StarnessActor::spawn(&chart, async_cb);
            let (Ok(mut runner), Ok(actor)) = (sync_res, async_res) else {
                return Ok(());
            };
            {
                let mut rx = actor.subscribe();
                while rx.borrow().in_flight_invokes > 0 && rx.borrow().status() == MachineStatus::Running {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }
            for (ei, fail) in ops {
                sync_fail.store(fail, Ordering::SeqCst);
                async_fail.store(fail, Ordering::SeqCst);
                let ev = TOPO_EVENTS[ei % TOPO_EVENTS.len()];
                let s_res = runner.send(ev);
                let a_res = actor.send(ev).await;
                if s_res.is_err() || a_res.is_err() {
                    break;
                }
                let mut rx = actor.subscribe();
                while rx.borrow().in_flight_invokes > 0 && rx.borrow().status() == MachineStatus::Running {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                let sync_snap = runner.snapshot();
                let Ok(async_snap) = actor.snapshot().await else {
                    break;
                };
                prop_assert_eq!(&sync_snap.active_states, &async_snap.active_states);
                prop_assert_eq!(sync_snap.status(), async_snap.status());
                prop_assert_eq!(&sync_snap.history, &async_snap.history);
                prop_assert_eq!(&sync_snap.deep_history, &async_snap.deep_history);
                prop_assert_eq!(sync_snap.output(), async_snap.output());
            }
            actor.stop().await;
            Ok(())
        }).unwrap();
    }

    #[test]
    fn completeness_features_fuzz_invariants_and_rehydrate_roundtrip(
        ops in prop::collection::vec(0usize..9, 1..40),
        rehydrate_at in 0usize..40,
    ) {
        let src = r#"
Ctx = record(steps = field(int, 0))
S = state_space("boot", "work", "r1", "r2", "idle", "active", "done", "hist", "paused", "finished")

def inc(ctx, _ev):
    return update(ctx, steps = ctx.steps + 1)

chart = statechart(
    id = "completeness_fuzz",
    initial = S.boot,
    context = Ctx(),
    states = {
        S.boot: state(
            entry = [assign(inc)],
            exit = [assign(inc)],
            on = [
                transition(event = "JUMP_BOTH", target = [state_id("work.r1.active"), state_id("work.r2.active")]),
                transition(event = "net.*", target = S.work),
                transition(event = "*", target = S.work),
            ],
        ),
        S.work: parallel_state(
            entry = [assign(inc)],
            exit = [assign(inc)],
            on_done = S.finished,
            on = [
                transition(event = "PAUSE", target = S.paused),
                transition(event = "net.http.*", assign = inc),
            ],
            states = {
                S.r1: compound_state(
                    initial = S.idle,
                    states = {
                        S.idle: state(
                            entry = [assign(inc)],
                            on = [
                                transition(event = "R1_ACT", target = S.active),
                                forbid(event = "net.blocked.*"),
                            ],
                        ),
                        S.active: state(
                            exit = [assign(inc)],
                            on = [transition(event = "R1_DONE", target = S.done)],
                        ),
                        S.done: final_state(),
                        S.hist: deep_history(target = S.idle),
                    },
                ),
                S.r2: compound_state(
                    initial = S.idle,
                    states = {
                        S.idle: state(
                            entry = [assign(inc)],
                            on = [transition(event = "R2_ACT", target = S.active)],
                        ),
                        S.active: state(
                            exit = [assign(inc)],
                            on = [transition(event = "R2_DONE", target = S.done)],
                        ),
                        S.done: final_state(),
                    },
                ),
            },
        ),
        S.paused: state(
            on = [
                transition(event = "RESUME_HIST", target = state_id("work.r1.hist")),
                transition(event = "JUMP_BOTH", target = [state_id("work.r1.active"), state_id("work.r2.active")]),
            ],
        ),
        S.finished: final_state(entry = [assign(inc)]),
    },
)
"#;
        let chart = compile_starlark_str("completeness_fuzz.star", src, None).expect("compile");
        let xml1 = starness_runtime::to_scxml(&chart.ir);
        let xml2 = starness_runtime::to_scxml(&chart.ir);
        prop_assert_eq!(xml1, xml2);

        let graph = Arc::new(IrGraph::from_ir(&chart.ir));
        let host = starness_runtime::engine::ChartEngineHost::new(
            Arc::new(chart.clone()),
            HostCallbacks::new(),
            None,
            0,
        );
        let mut engine = Engine::new(Arc::clone(&graph), Arc::new(SimulatedClock::new()));
        engine.start(&host).expect("start");
        assert_valid_configuration(&engine);

        const EVENTS: &[&str] = &[
            "JUMP_BOTH",
            "net.tcp.open",
            "net.http.get",
            "net.blocked.drop",
            "R1_ACT",
            "R1_DONE",
            "R2_ACT",
            "R2_DONE",
            "PAUSE",
        ];

        for (step_idx, op) in ops.into_iter().enumerate() {
            let ev_name = if step_idx % 5 == 4 {
                "RESUME_HIST"
            } else {
                EVENTS[op % EVENTS.len()]
            };
            let prev_steps = engine.context()["steps"].as_i64().unwrap_or(0);
            let _ = engine.step(&EngineEvent::external(ev_name, json!({})), &host);
            assert_valid_configuration(&engine);
            let cur_steps = engine.context()["steps"].as_i64().unwrap_or(0);
            prop_assert!(cur_steps >= prev_steps, "assign step counter must be monotonic");

            if step_idx == rehydrate_at % 20 {
                let snap = engine.snapshot();
                let mut rehydrated =
                    Engine::new(Arc::clone(&graph), Arc::new(SimulatedClock::new()));
                rehydrated.rehydrate(&snap, &host).expect("rehydrate");
                assert_valid_configuration(&rehydrated);
                prop_assert_eq!(rehydrated.active_leaf_rel_ids(), engine.active_leaf_rel_ids());
                engine = rehydrated;
            }
        }
    }
}
