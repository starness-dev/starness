pub mod actor;
pub mod clock;
pub mod host;
pub mod step;
pub mod types;

pub use actor::{ActorHandle, ActorMailbox, ChildMailboxEntry, ChildMailboxMap};
pub(crate) use actor::{ActorReceiver, ActorSender, actor_channel};
pub use clock::{EngineClock, RealClock, SimulatedClock};
pub use host::{ChartEngineHost, origin_to_value};
pub use step::{Engine, EngineHost, event_matches, extract_fatal_abort};
pub use types::{
    ActorView, ChildId, DEFAULT_MAX_MICROSTEPS, EmittedEvent, EngineConfig, EngineEvent,
    EngineLifecycle, EngineSnapshot, EventOrigin, FatalAbort, InvokeSpec, InvokeToken, IrGraph,
    IrNode, LogEntry, MachineStatus, NodeId, PersistedRaise, PersistedTimer, SpawnSpec,
    StepEffects, StepReport, StopReason, TimerDeadline, TimerId, earliest_wall_epoch_ms,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use starness_starlark::compile_starlark_str;

    use super::*;
    use crate::trace::TraceEvent;
    use crate::{HostCallbacks, StarnessActor, StarnessSyncRunner};

    #[tokio::test]
    async fn dynamic_final_output_evaluated_on_entry() {
        let src = r#"
Ctx = record(count = field(int, 3))
S = state_space("idle", "done")
chart = statechart(
    id = "dyn_out",
    initial = S.idle,
    context = Ctx(),
    states = {
        S.idle: state(on = [transition(event = "FINISH", target = S.done)]),
        S.done: final_state(output = lambda ctx: {"total": ctx.count * 2}),
    },
)
"#;
        let chart = compile_starlark_str("dyn_out.star", src, None).expect("compile");

        let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");
        let mut rx = runner.subscribe_traces();
        runner.send("FINISH").expect("FINISH");
        assert!(runner.is_done());
        assert_eq!(runner.output(), &json!({"total": 6}));

        let trace_out = rx.drain().into_iter().find_map(|r| match r.event {
            TraceEvent::Transition { output, .. } if !output.is_null() => Some(output),
            _ => None,
        });
        assert_eq!(trace_out, Some(json!({"total": 6})));

        let actor = StarnessActor::spawn(&chart, HostCallbacks::new()).expect("spawn");
        actor.send("FINISH").await.expect("FINISH");
        actor.wait_done().await.expect("wait_done");
        assert_eq!(actor.output(), json!({"total": 6}));
        actor.stop().await;
    }

    #[test]
    fn engine_snapshot_next_wake_picks_earliest_wall_epoch_and_ignores_relative() {
        let snap_rel_only = EngineSnapshot {
            active_states: vec!["wait".into()],
            history: std::collections::HashMap::new(),
            deep_history: std::collections::HashMap::new(),
            context: json!({}),
            lifecycle: EngineLifecycle::Running,
            pending_timers: vec![PersistedTimer {
                owner_state: "wait".into(),
                after_index: 0,
                deadline: TimerDeadline::RelativeMs { remaining_ms: 500.0 },
            }],
            pending_raises: vec![PersistedRaise {
                send_id: None,
                event: "PING".into(),
                payload: json!({}),
                deadline: TimerDeadline::RelativeMs { remaining_ms: 200.0 },
            }],
        };
        assert_eq!(snap_rel_only.next_wake_at_epoch_ms(), None);

        let snap_mixed = EngineSnapshot {
            pending_timers: vec![
                PersistedTimer {
                    owner_state: "wait".into(),
                    after_index: 0,
                    deadline: TimerDeadline::RelativeMs { remaining_ms: 1.0 },
                },
                PersistedTimer {
                    owner_state: "wait".into(),
                    after_index: 1,
                    deadline: TimerDeadline::WallEpochMs {
                        due_at_epoch_ms: 5_000,
                    },
                },
            ],
            pending_raises: vec![PersistedRaise {
                send_id: Some("r1".into()),
                event: "REMIND".into(),
                payload: json!({}),
                deadline: TimerDeadline::WallEpochMs {
                    due_at_epoch_ms: 3_000,
                },
            }],
            ..snap_rel_only
        };
        assert_eq!(snap_mixed.next_wake_at_epoch_ms(), Some(3_000));
    }

    #[tokio::test]
    async fn starness_clock_is_deterministic_in_sync_runner_and_actor() {
        let src = r#"
load("@starness/clock", "invoke_clock", "clock_result")

Ctx = record(
    epoch_ms = field(int, 0),
    rfc3339 = field(str, ""),
    tz = field(str, ""),
)

def save_clock(ctx, ev):
    res = clock_result(ev)
    return Ctx(epoch_ms = res.epoch_ms, rfc3339 = res.rfc3339, tz = res.tz)

S = state_space("reading_utc", "waiting", "reading_offset", "done")
chart = statechart(
    id = "clock_demo",
    initial = S.reading_utc,
    context = Ctx(),
    states = {
        S.reading_utc: state(
            invoke = invoke_clock(
                id = "utc",
                tz = "UTC",
                on_done = outcome(target = S.waiting, assign = save_clock),
            ),
        ),
        S.waiting: state(on = [transition(event = "NEXT", target = S.reading_offset)]),
        S.reading_offset: state(
            invoke = invoke_clock(
                id = "offset",
                tz = "-05:00",
                on_done = outcome(target = S.done, assign = save_clock),
            ),
        ),
        S.done: final_state(output = lambda ctx: {
            "epoch_ms": ctx.epoch_ms,
            "rfc3339": ctx.rfc3339,
            "tz": ctx.tz,
        }),
    },
)
"#;
        let chart = compile_starlark_str("clock_demo.star", src, None).expect("compile");

        let sync_clock = SimulatedClock::with_wall_epoch_ms(1_700_000_000_250);
        let mut runner = StarnessSyncRunner::start_with_sim_clock(
            &chart,
            HostCallbacks::new(),
            sync_clock.clone(),
        )
        .expect("sync start");
        assert!(runner.is_in("waiting"));
        assert_eq!(runner.context()["epoch_ms"], 1_700_000_000_250_i64);
        assert_eq!(runner.context()["rfc3339"], "2023-11-14T22:13:20.250Z");
        assert_eq!(runner.context()["tz"], "UTC");

        sync_clock.advance_ms(3_600_750.0);
        runner.send("NEXT").expect("NEXT");
        assert!(runner.is_done());
        assert_eq!(
            runner.output(),
            &json!({
                "epoch_ms": 1_700_003_601_000_i64,
                "rfc3339": "2023-11-14T18:13:21.000-05:00",
                "tz": "-05:00",
            })
        );

        let actor_clock = SimulatedClock::with_wall_epoch_ms(1_700_000_000_250);
        let actor = StarnessActor::spawn_with_clock(
            &chart,
            HostCallbacks::new(),
            Arc::new(actor_clock.clone()),
        )
        .expect("actor spawn");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let ctx1 = actor.context().await.unwrap();
        assert_eq!(ctx1["epoch_ms"], 1_700_000_000_250_i64);
        assert_eq!(ctx1["rfc3339"], "2023-11-14T22:13:20.250Z");

        actor_clock.advance_ms(3_600_750.0);
        actor.send("NEXT").await.expect("NEXT");
        actor.wait_done().await.expect("wait_done");
        assert_eq!(
            actor.output(),
            json!({
                "epoch_ms": 1_700_003_601_000_i64,
                "rfc3339": "2023-11-14T18:13:21.000-05:00",
                "tz": "-05:00",
            })
        );
        actor.stop().await;
    }

    #[test]
    fn simulated_clock_set_ms_and_snapshot_deadlines_stay_stable() {
        let clock = SimulatedClock::with_wall_epoch_ms(1_700_000_000_000);
        clock.advance_ms(5_000.0);
        assert_eq!(clock.now_ms(), 5_000.0);
        assert_eq!(clock.wall_epoch_ms(), Some(1_700_000_005_000));
        clock.set_ms(2_000.0);
        assert_eq!(clock.now_ms(), 2_000.0);
        assert_eq!(clock.wall_epoch_ms(), Some(1_700_000_002_000));

        let src = r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "stable_deadline",
    initial = S.waiting,
    states = {
        S.waiting: state(after = [after(delay = 30000, outcomes = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("stable.star", src, None).unwrap();
        let mut runner = StarnessSyncRunner::start_with_sim_clock(
            &chart,
            HostCallbacks::new(),
            clock.clone(),
        )
        .unwrap();
        let snap1 = runner.snapshot();
        clock.set_wall_epoch_ms(1_800_000_000_000);
        let snap2 = runner.snapshot();
        assert_eq!(snap1.next_wake_at_epoch_ms(), Some(1_700_000_032_000));
        assert_eq!(
            snap2.next_wake_at_epoch_ms(),
            snap1.next_wake_at_epoch_ms(),
            "persisted WallEpochMs deadline must remain immutable across snapshots"
        );
        let _ = runner.send("NOOP");
    }

    #[tokio::test]
    async fn clock_propagates_to_child_statechart_and_supports_dynamic_tz() {
        let child_src = r#"
load("@starness/clock", "invoke_clock", "clock_result")

ChildCtx = record(tz = field(str, "-05:00"), rfc3339 = field(str, ""), epoch_ms = field(int, 0))
S = state_space("tick", "done")
chart = statechart(
    id = "child_clock",
    initial = S.tick,
    context = ChildCtx(),
    states = {
        S.tick: state(
            invoke = invoke_clock(
                tz = lambda ctx: ctx.tz,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(
                        ctx,
                        rfc3339 = clock_result(ev).rfc3339,
                        epoch_ms = clock_result(ev).epoch_ms,
                    ),
                ),
            ),
        ),
        S.done: final_state(output = lambda ctx: {"rfc3339": ctx.rfc3339, "epoch_ms": ctx.epoch_ms}),
    },
)
"#;
        let parent_src = r#"
load("@starness/statechart", "invoke_statechart", "statechart_output")
load("child_clock.star", child_chart = "chart")

ParentCtx = record(out = field(dict, {}))
S = state_space("call", "done")
chart = statechart(
    id = "parent_clock",
    initial = S.call,
    context = ParentCtx(),
    states = {
        S.call: state(
            invoke = invoke_statechart(
                chart = child_chart,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, out = statechart_output(ev)),
                ),
            ),
        ),
        S.done: final_state(output = lambda ctx: ctx.out),
    },
)
"#;
        let resolver = starness_starlark::InMemoryResolver::new(std::collections::HashMap::from([
            ("child_clock.star".to_owned(), child_src.to_owned()),
        ]));
        let compiled =
            starness_starlark::compile_with_resolver("parent_clock.star", parent_src, "chart", &resolver)
                .unwrap();
        let clock = SimulatedClock::with_wall_epoch_ms(1_700_000_000_123);
        let actor = StarnessActor::spawn_with_clock(
            &compiled,
            HostCallbacks::with_builtins(),
            Arc::new(clock),
        )
        .unwrap();
        actor.wait_done().await.unwrap();
        assert_eq!(
            actor.output(),
            json!({
                "epoch_ms": 1_700_000_000_123_i64,
                "rfc3339": "2023-11-14T17:13:20.123-05:00",
            })
        );
        actor.stop().await;
    }

    #[tokio::test]
    async fn fatal_abort_halts_without_routing_to_on_error() {
        let src = r#"
S = state_space("running", "fallback", "done")
chart = statechart(
    id = "abort_test",
    initial = S.running,
    states = {
        S.running: state(
            invoke = invoke(
                src = "WORK",
                on_done = S.done,
                on_error = S.fallback,
            ),
        ),
        S.fallback: final_state(),
        S.done: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("abort_test.star", src, None).expect("compile");

        let sync_cb = HostCallbacks::new().on_sync_service("WORK", |_exec, _ctx, _inp| {
            Err(anyhow::Error::new(FatalAbort("boom".to_owned())))
        });
        let runner = StarnessSyncRunner::start(&chart, sync_cb).expect("start returns aborted runner");
        assert_eq!(runner.status(), MachineStatus::Stopped);
        assert_eq!(
            runner.stop_reason(),
            Some(&StopReason::Aborted {
                reason: "boom".to_owned(),
            })
        );
        assert!(runner.is_in("running"));
        assert!(!runner.is_in("fallback"));

        let async_cb = HostCallbacks::new().on_async_service("WORK", |_exec, _ctx, _inp| async move {
            Err(anyhow::Error::new(FatalAbort("async_boom".to_owned())))
        });
        let actor = StarnessActor::spawn(&chart, async_cb).expect("spawn");
        let mut rx = actor.subscribe();
        let final_view = loop {
            let v = rx.borrow().clone();
            if v.status() != MachineStatus::Running {
                break v;
            }
            rx.changed().await.expect("actor channel open");
        };
        assert_eq!(final_view.status(), MachineStatus::Stopped);
        assert_eq!(
            final_view.stop_reason(),
            Some(&StopReason::Aborted {
                reason: "async_boom".to_owned(),
            })
        );
        assert!(actor.is_in("running"));
        assert!(!actor.is_in("fallback"));
        actor.stop().await;
    }

    #[tokio::test]
    async fn snapshot_rehydrate_preserves_state_history_and_context_without_rerunning_entry() {
        let src = r#"
Ctx = record(note = field(str, ""))
S = state_space("work", "work_hist", "step_a", "step_b", "paused", "done")
chart = statechart(
    id = "rehydrate_test",
    initial = S.work,
    context = Ctx(),
    states = {
        S.work: compound_state(
            initial = S.step_a,
            on = [transition(event = "PAUSE", target = S.paused)],
            states = {
                S.work_hist: shallow_history(target = S.step_a),
                S.step_a: state(
                    on = [
                        transition(
                            event = "NEXT",
                            target = S.step_b,
                            assign = lambda ctx, _ev: update(ctx, note = "at_b"),
                        ),
                    ],
                ),
                S.step_b: state(
                    on = [transition(event = "DONE", target = S.done)],
                ),
            },
        ),
        S.paused: state(
            entry = ["ON_PAUSE"],
            on = [transition(event = "RESUME", target = S.work_hist)],
        ),
        S.done: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("rehydrate_test.star", src, None).expect("compile");

        let first_entries = Arc::new(AtomicUsize::new(0));
        let fe_clone = Arc::clone(&first_entries);
        let first_cb = HostCallbacks::new().on_action("ON_PAUSE", move |_ctx, _ev| {
            fe_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let a1 = StarnessActor::spawn(&chart, first_cb).expect("spawn 1");
        a1.send("NEXT").await.expect("NEXT");
        a1.send("PAUSE").await.expect("PAUSE");
        assert_eq!(first_entries.load(Ordering::SeqCst), 1);
        let snap = a1.snapshot().await.expect("snapshot");
        a1.stop().await;

        assert_eq!(snap.active_states, vec!["paused".to_owned()]);
        assert_eq!(snap.history.get("work").map(String::as_str), Some("step_b"));
        assert_eq!(snap.context["note"], json!("at_b"));

        let second_entries = Arc::new(AtomicUsize::new(0));
        let se_clone = Arc::clone(&second_entries);
        let second_cb = HostCallbacks::new().on_action("ON_PAUSE", move |_ctx, _ev| {
            se_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let a2 = StarnessActor::spawn_from_snapshot(&chart, second_cb, snap).expect("spawn 2");
        assert_eq!(second_entries.load(Ordering::SeqCst), 0);
        assert!(a2.is_in("paused"));
        assert_eq!(a2.context().await.unwrap()["note"], json!("at_b"));

        a2.send("RESUME").await.expect("RESUME");
        assert!(a2.is_in("step_b"));
        a2.stop().await;
    }

    #[tokio::test]
    async fn actor_view_tracks_in_flight_invokes_and_cancels_on_exit() {
        let src = r#"
S = state_space("working", "cancelled", "done")
chart = statechart(
    id = "inflight_test",
    initial = S.working,
    states = {
        S.working: state(
            invoke = invoke(src = "SLOW", on_done = S.done),
            on = [transition(event = "CANCEL", target = S.cancelled)],
        ),
        S.cancelled: final_state(),
        S.done: final_state(),
    },
)
"#;
        let chart = compile_starlark_str("inflight_test.star", src, None).expect("compile");
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_svc = Arc::clone(&gate);
        let cb = HostCallbacks::new().on_async_service("SLOW", move |_exec, _ctx, _inp| {
            let g = Arc::clone(&gate_svc);
            async move {
                g.notified().await;
                Ok(json!({}))
            }
        });

        let actor = StarnessActor::spawn(&chart, cb).expect("spawn");
        assert_eq!(actor.subscribe().borrow().in_flight_invokes, 1);

        actor.send("CANCEL").await.expect("CANCEL");
        let view = actor.subscribe().borrow().clone();
        assert_eq!(view.in_flight_invokes, 0);
        assert_eq!(view.status(), MachineStatus::Done);
        assert!(actor.is_in("cancelled"));
        actor.stop().await;
    }

    #[test]
    fn always_cycle_guard_errors_cleanly() {
        let src = r#"
S = state_space("a", "b")
chart = statechart(
    id = "cycle_test",
    initial = S.a,
    states = {
        S.a: state(always = S.b),
        S.b: state(always = S.a),
    },
)
"#;
        let chart = compile_starlark_str("cycle_test.star", src, None).expect("compile");
        let err = match StarnessSyncRunner::start(&chart, HostCallbacks::new()) {
            Ok(_) => panic!("cycle should error"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("max microsteps"), "got: {err}");
    }

    #[test]
    fn custom_max_microsteps_and_lifecycle_transitions() {
        let src = r#"
S = state_space("a", "b")
chart = statechart(
    id = "custom_cycle",
    initial = S.a,
    states = {
        S.a: state(always = S.b),
        S.b: state(always = S.a),
    },
)
"#;
        let chart = compile_starlark_str("custom_cycle.star", src, None).expect("compile");
        let graph = Arc::new(IrGraph::from_ir(&chart.ir));
        let clock: Arc<dyn EngineClock> = Arc::new(SimulatedClock::new());
        let mut engine = Engine::with_config(graph, clock, EngineConfig { max_microsteps: 3 });
        assert_eq!(engine.lifecycle(), &EngineLifecycle::Unstarted);
        assert_eq!(engine.config().max_microsteps, 3);
        let host = ChartEngineHost::new(Arc::new(chart), HostCallbacks::new(), None, 0);
        let err = engine.start(&host).expect_err("should trip at 3 microsteps");
        assert!(err.to_string().contains("(3)"), "got: {err}");
        assert!(matches!(engine.lifecycle(), EngineLifecycle::Failed { .. }));
        assert_eq!(engine.status(), MachineStatus::Error);
    }

    #[test]
    fn deep_history_restores_nested_active_state() {
        let src = r#"
S = state_space("work", "work_deep", "phase", "phase_a", "phase_b", "paused")
chart = statechart(
    id = "deep_hist_test",
    initial = S.work,
    states = {
        S.work: compound_state(
            initial = S.phase,
            on = [transition(event = "PAUSE", target = S.paused)],
            states = {
                S.work_deep: deep_history(target = S.phase),
                S.phase: compound_state(
                    initial = S.phase_a,
                    states = {
                        S.phase_a: state(on = [transition(event = "ADVANCE", target = S.phase_b)]),
                        S.phase_b: state(),
                    },
                ),
            },
        ),
        S.paused: state(on = [transition(event = "RESUME", target = S.work_deep)]),
    },
)
"#;
        let chart = compile_starlark_str("deep_hist_test.star", src, None).expect("compile");
        let mut runner = StarnessSyncRunner::start(&chart, HostCallbacks::new()).expect("start");
        assert!(runner.is_in("phase_a"));

        runner.send("ADVANCE").expect("ADVANCE");
        assert!(runner.is_in("phase_b"));

        runner.send("PAUSE").expect("PAUSE");
        assert!(runner.is_in("paused"));

        runner.send("RESUME").expect("RESUME");
        assert!(runner.is_in("phase_b"));
        assert!(!runner.is_in("phase_a"));
    }

    #[test]
    fn snapshot_lifecycle_and_timer_deadline_serde_roundtrip() {
        let snap = EngineSnapshot {
            active_states: vec!["waiting".to_owned()],
            history: Default::default(),
            deep_history: Default::default(),
            context: json!({"count": 42, "ratio": 3.25}),
            lifecycle: EngineLifecycle::Done {
                output: json!({"total": 99, "ok": true}),
            },
            pending_timers: vec![
                PersistedTimer {
                    owner_state: "waiting".to_owned(),
                    after_index: 0,
                    deadline: TimerDeadline::RelativeMs {
                        remaining_ms: 123.5,
                    },
                },
                PersistedTimer {
                    owner_state: "waiting".to_owned(),
                    after_index: 1,
                    deadline: TimerDeadline::WallEpochMs {
                        due_at_epoch_ms: 1_700_000_000_000,
                    },
                },
            ],
            pending_raises: vec![PersistedRaise {
                send_id: Some("r1".to_owned()),
                event: "PING".to_owned(),
                payload: json!({"n": 7}),
                deadline: TimerDeadline::WallEpochMs {
                    due_at_epoch_ms: 1_700_000_005_000,
                },
            }],
        };

        let raw = serde_json::to_string(&snap).expect("serialize EngineSnapshot");
        let parsed: EngineSnapshot = serde_json::from_str(&raw).expect("deserialize EngineSnapshot");
        assert_eq!(parsed, snap);

        for lc in [
            EngineLifecycle::Unstarted,
            EngineLifecycle::Running,
            EngineLifecycle::Done {
                output: json!({"n": 1}),
            },
            EngineLifecycle::Stopped {
                reason: StopReason::Cancelled,
            },
            EngineLifecycle::Stopped {
                reason: StopReason::Aborted {
                    reason: "halt".to_owned(),
                },
            },
            EngineLifecycle::Failed {
                error: "boom".to_owned(),
            },
        ] {
            let s = serde_json::to_string(&lc).expect("serialize lifecycle");
            let back: EngineLifecycle = serde_json::from_str(&s).expect("deserialize lifecycle");
            assert_eq!(back, lc);
        }
    }
}
