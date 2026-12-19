//! End-to-end SQLite crash/restart durability tests for the owned engine.
//!
//! Exercises file-backed WAL `SqliteStore` persistence and `StarnessActor::spawn_instance_from_snapshot`
//! across simulated process restarts:
//! - Active `Parallel` regions restored without re-firing `entry` actions
//! - `deep_history` persisted to SQLite, re-opened from disk, and restored via deep history
//! - Backwards-compatible migration when opening a legacy SQLite DB without the `deep_history` column
//! - State with `always` transition settling cleanly on rehydrate
//! - Pending `after` timer armed on rehydrated state firing after restart

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use starness_runtime::engine::{EngineSnapshot, MachineStatus};
use starness_runtime::{
    HostCallbacks, InstanceSnapshot, InstanceStatus, SqliteStore, StarnessActor,
};
use starness_starlark::compile_starlark_str;

fn temp_db_path(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("starness_durability_{name}_{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("state.db")
}

fn engine_to_instance_snapshot(
    machine: &str,
    id: &str,
    es: &EngineSnapshot,
) -> InstanceSnapshot {
    InstanceSnapshot {
        machine: machine.to_owned(),
        id: id.to_owned(),
        status: if es.status == MachineStatus::Done {
            InstanceStatus::Completed
        } else {
            InstanceStatus::Waiting
        },
        done: es.status == MachineStatus::Done,
        active_states: es.active_states.clone(),
        history: es.history.clone(),
        deep_history: es.deep_history.clone(),
        pending_timers: es.pending_timers.clone(),
        pending_raises: es.pending_raises.clone(),
        context: es.context.clone(),
        output: es.output.clone(),
        error: es.error.clone(),
        created_at_ms: 1000,
        updated_at_ms: 2000,
    }
}

fn instance_to_engine_snapshot(snap: &InstanceSnapshot) -> EngineSnapshot {
    EngineSnapshot {
        active_states: snap.active_states.clone(),
        history: snap.history.clone(),
        deep_history: snap.deep_history.clone(),
        context: snap.context.clone(),
        status: MachineStatus::Running,
        output: snap.output.clone(),
        error: snap.error.clone(),
        pending_timers: snap.pending_timers.clone(),
        pending_raises: snap.pending_raises.clone(),
    }
}

#[tokio::test]
async fn sqlite_restart_restores_parallel_regions_without_refiring_entry_actions() {
    let src = r#"
S = state_space("par", "r1", "r1a", "r1b", "r1_done", "r2", "r2a", "r2_done", "done")
chart = statechart(
    id = "par_durable",
    initial = S.par,
    states = {
        S.par: parallel_state(
            entry = ["on_enter_par"],
            on_done = S.done,
            states = {
                S.r1: compound_state(
                    initial = S.r1a,
                    states = {
                        S.r1a: state(
                            entry = ["on_enter_r1a"],
                            on = [transition(event = "R1_STEP", target = S.r1b)],
                        ),
                        S.r1b: state(
                            entry = ["on_enter_r1b"],
                            on = [transition(event = "R1_FIN", target = S.r1_done)],
                        ),
                        S.r1_done: final_state(),
                    },
                ),
                S.r2: compound_state(
                    initial = S.r2a,
                    states = {
                        S.r2a: state(
                            entry = ["on_enter_r2a"],
                            on = [transition(event = "R2_FIN", target = S.r2_done)],
                        ),
                        S.r2_done: final_state(),
                    },
                ),
            },
        ),
        S.done: final_state(output = {"restarted": True}),
    },
)
"#;
    let chart = compile_starlark_str("par_durable.star", src, None).unwrap();
    let db_path = temp_db_path("parallel");

    // Process 1: start, advance r1 -> r1b, persist to SQLite, drop actor & store.
    {
        let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
        let entries = Arc::new(AtomicUsize::new(0));
        let e1 = Arc::clone(&entries);
        let e2 = Arc::clone(&entries);
        let e3 = Arc::clone(&entries);
        let e4 = Arc::clone(&entries);
        let cb = HostCallbacks::new()
            .on_action("on_enter_par", move |_, _| {
                e1.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_action("on_enter_r1a", move |_, _| {
                e2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_action("on_enter_r1b", move |_, _| {
                e3.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_action("on_enter_r2a", move |_, _| {
                e4.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });

        let actor = StarnessActor::spawn_instance(&chart, cb, "inst-1", 0).unwrap();
        actor.send("R1_STEP").await.unwrap();
        assert_eq!(entries.load(Ordering::SeqCst), 4);

        let es = actor.snapshot().await.unwrap();
        assert_eq!(es.active_states, vec!["par.r1.r1b", "par.r2.r2a"]);
        store
            .upsert_instance(&engine_to_instance_snapshot("par_durable", "inst-1", &es))
            .unwrap();
        actor.stop().await;
    }

    // Process 2: reopen SQLite, rehydrate actor, verify entry actions do NOT re-fire!
    {
        let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
        let saved = store
            .get_instance("par_durable", "inst-1")
            .unwrap()
            .expect("persisted instance");
        let rehydrate_entries = Arc::new(AtomicUsize::new(0));
        let c1 = Arc::clone(&rehydrate_entries);
        let c2 = Arc::clone(&rehydrate_entries);
        let c3 = Arc::clone(&rehydrate_entries);
        let c4 = Arc::clone(&rehydrate_entries);
        let cb = HostCallbacks::new()
            .on_action("on_enter_par", move |_, _| {
                c1.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_action("on_enter_r1a", move |_, _| {
                c2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_action("on_enter_r1b", move |_, _| {
                c3.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .on_action("on_enter_r2a", move |_, _| {
                c4.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });

        let actor = StarnessActor::spawn_instance_from_snapshot(
            &chart,
            cb,
            "inst-1",
            0,
            instance_to_engine_snapshot(&saved),
        )
        .unwrap();
        assert_eq!(rehydrate_entries.load(Ordering::SeqCst), 0);
        assert_eq!(
            actor.snapshot().await.unwrap().active_states,
            vec!["par.r1.r1b", "par.r2.r2a"]
        );

        actor.send("R1_FIN").await.unwrap();
        actor.send("R2_FIN").await.unwrap();
        actor.wait_done().await.unwrap();
        assert!(actor.is_done());
        assert_eq!(actor.output(), json!({"restarted": true}));
    }

    let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
}

#[tokio::test]
async fn sqlite_restart_persists_and_restores_deep_history() {
    let src = r#"
S = state_space("work", "work_dh", "inner", "in_a", "in_b", "paused", "done")
chart = statechart(
    id = "dh_durable",
    initial = S.work,
    states = {
        S.work: compound_state(
            initial = S.inner,
            on = [transition(event = "PAUSE", target = S.paused)],
            states = {
                S.work_dh: deep_history(target = S.inner),
                S.inner: compound_state(
                    initial = S.in_a,
                    states = {
                        S.in_a: state(on = [transition(event = "STEP", target = S.in_b)]),
                        S.in_b: state(on = [transition(event = "FINISH", target = S.done)]),
                    },
                ),
            },
        ),
        S.paused: state(on = [transition(event = "RESUME_DEEP", target = S.work_dh)]),
        S.done: final_state(),
    },
)
"#;
    let chart = compile_starlark_str("dh_durable.star", src, None).unwrap();
    let db_path = temp_db_path("deep_history");

    // Process 1: advance to work.inner.in_b, pause (recording deep_history), persist to SQLite.
    {
        let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
        let actor =
            StarnessActor::spawn_instance(&chart, HostCallbacks::new(), "dh-1", 0).unwrap();
        actor.send("STEP").await.unwrap();
        actor.send("PAUSE").await.unwrap();
        let es = actor.snapshot().await.unwrap();
        assert_eq!(es.active_states, vec!["paused"]);
        assert_eq!(
            es.deep_history.get("work"),
            Some(&vec!["work.inner.in_b".to_owned()])
        );
        store
            .upsert_instance(&engine_to_instance_snapshot("dh_durable", "dh-1", &es))
            .unwrap();
        actor.stop().await;
    }

    // Process 2: reopen SQLite from disk, rehydrate, RESUME_DEEP -> must land in `work.inner.in_b`!
    {
        let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
        let saved = store
            .get_instance("dh_durable", "dh-1")
            .unwrap()
            .expect("persisted instance");
        assert_eq!(
            saved.deep_history.get("work"),
            Some(&vec!["work.inner.in_b".to_owned()])
        );

        let actor = StarnessActor::spawn_instance_from_snapshot(
            &chart,
            HostCallbacks::new(),
            "dh-1",
            0,
            instance_to_engine_snapshot(&saved),
        )
        .unwrap();
        actor.send("RESUME_DEEP").await.unwrap();
        assert_eq!(
            actor.snapshot().await.unwrap().active_states,
            vec!["work.inner.in_b"]
        );
        actor.send("FINISH").await.unwrap();
        actor.wait_done().await.unwrap();
        assert!(actor.is_done());
    }

    let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
}

#[test]
fn sqlite_store_migrates_legacy_db_without_deep_history_column() {
    let db_path = temp_db_path("legacy_migration");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE instances (
                 machine_id     TEXT NOT NULL,
                 instance_id    TEXT NOT NULL,
                 status         TEXT NOT NULL,
                 done           INTEGER NOT NULL,
                 active_states  TEXT NOT NULL,
                 history        TEXT NOT NULL,
                 context        TEXT NOT NULL,
                 output         TEXT NOT NULL,
                 error          TEXT,
                 created_at_ms  INTEGER NOT NULL,
                 updated_at_ms  INTEGER NOT NULL,
                 PRIMARY KEY (machine_id, instance_id)
             );
             INSERT INTO instances VALUES (
                 'legacy_m', 'inst-legacy', 'waiting', 0, '[\"idle\"]', '{}', '{}', 'null', NULL, 10, 20
             );",
        )
        .unwrap();
    }

    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    let fetched = store
        .get_instance("legacy_m", "inst-legacy")
        .unwrap()
        .expect("legacy row readable");
    assert_eq!(fetched.active_states, vec!["idle"]);
    assert!(fetched.deep_history.is_empty());

    let mut updated = fetched.clone();
    updated
        .deep_history
        .insert("work".into(), vec!["work.inner.b".into()]);
    store.upsert_instance(&updated).unwrap();

    let refetched = store
        .get_instance("legacy_m", "inst-legacy")
        .unwrap()
        .unwrap();
    assert_eq!(
        refetched.deep_history.get("work"),
        Some(&vec!["work.inner.b".to_owned()])
    );

    let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
}

#[tokio::test]
async fn sqlite_restart_settles_always_transition_on_rehydrate() {
    let src = r#"
Ctx = record(ready = field(bool, False))
S = state_space("gate", "done")
chart = statechart(
    id = "always_durable",
    initial = S.gate,
    context = Ctx(),
    states = {
        S.gate: state(
            always = outcome(target = S.done, guard = lambda ctx, _ev: ctx.ready),
        ),
        S.done: final_state(output = {"settled": True}),
    },
)
"#;
    let chart = compile_starlark_str("always_durable.star", src, None).unwrap();
    let db_path = temp_db_path("always");

    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    let snap = InstanceSnapshot {
        machine: "always_durable".into(),
        id: "alw-1".into(),
        status: InstanceStatus::Waiting,
        done: false,
        active_states: vec!["gate".into()],
        history: HashMap::new(),
        deep_history: HashMap::new(),
        pending_timers: Vec::new(),
        pending_raises: Vec::new(),
        context: json!({"ready": true}),
        output: Value::Null,
        error: None,
        created_at_ms: 100,
        updated_at_ms: 200,
    };
    store.upsert_instance(&snap).unwrap();
    drop(store);

    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    let loaded = store.get_instance("always_durable", "alw-1").unwrap().unwrap();
    let actor = StarnessActor::spawn_instance_from_snapshot(
        &chart,
        HostCallbacks::new(),
        "alw-1",
        0,
        instance_to_engine_snapshot(&loaded),
    )
    .unwrap();
    actor.wait_done().await.unwrap();
    assert!(actor.is_done());
    assert_eq!(actor.output(), json!({"settled": true}));

    let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
}

#[tokio::test]
async fn sqlite_restart_arms_pending_after_timer_on_rehydrated_state() {
    let src = r#"
S = state_space("waiting", "timed_out")
chart = statechart(
    id = "after_durable",
    initial = S.waiting,
    states = {
        S.waiting: state(
            after = [after(delay = 30, outcomes = S.timed_out)],
        ),
        S.timed_out: final_state(output = {"fired_after_restart": True}),
    },
)
"#;
    let chart = compile_starlark_str("after_durable.star", src, None).unwrap();
    let db_path = temp_db_path("after");

    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    let snap = InstanceSnapshot {
        machine: "after_durable".into(),
        id: "aft-1".into(),
        status: InstanceStatus::Active,
        done: false,
        active_states: vec!["waiting".into()],
        history: HashMap::new(),
        deep_history: HashMap::new(),
        pending_timers: Vec::new(),
        pending_raises: Vec::new(),
        context: json!({}),
        output: Value::Null,
        error: None,
        created_at_ms: 100,
        updated_at_ms: 200,
    };
    store.upsert_instance(&snap).unwrap();
    drop(store);

    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    let loaded = store.get_instance("after_durable", "aft-1").unwrap().unwrap();
    let actor = StarnessActor::spawn_instance_from_snapshot(
        &chart,
        HostCallbacks::new(),
        "aft-1",
        0,
        instance_to_engine_snapshot(&loaded),
    )
    .unwrap();

    tokio::time::timeout(Duration::from_secs(2), actor.wait_done())
        .await
        .expect("after timer must fire after rehydration")
        .unwrap();
    assert!(actor.is_done());
    assert_eq!(actor.output(), json!({"fired_after_restart": true}));

    let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
}

#[tokio::test]
async fn sqlite_restart_preserves_remaining_after_deadline_and_overdue_fires_immediately() {
    let src = r#"
S = state_space("waiting", "timed_out")
chart = statechart(
    id = "after_deadline",
    initial = S.waiting,
    states = {
        S.waiting: state(
            after = [after(delay = 60000, outcomes = S.timed_out)],
        ),
        S.timed_out: final_state(output = {"expired": True}),
    },
)
"#;
    let chart = compile_starlark_str("after_deadline.star", src, None).unwrap();
    let db_path = temp_db_path("after_deadline");

    // Process 1: start actor (60s timer), snapshot, and simulate that only 35ms remain.
    let actor1 = StarnessActor::spawn(&chart, HostCallbacks::new()).unwrap();
    let mut es = actor1.snapshot().await.unwrap();
    actor1.stop().await;
    assert_eq!(es.pending_timers.len(), 1);
    assert_eq!(es.pending_timers[0].owner_state, "waiting");
    es.pending_timers[0].remaining_ms = 35.0;
    es.pending_timers[0].due_at_epoch_ms = None;

    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    store
        .upsert_instance(&engine_to_instance_snapshot("after_deadline", "t-1", &es))
        .unwrap();
    drop(store);

    // Process 2: reload from SQLite — must fire in ~35ms, NOT reset to 60_000ms!
    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    let loaded = store.get_instance("after_deadline", "t-1").unwrap().unwrap();
    assert_eq!(loaded.pending_timers.len(), 1);
    let actor2 = StarnessActor::spawn_instance_from_snapshot(
        &chart,
        HostCallbacks::new(),
        "t-1",
        0,
        instance_to_engine_snapshot(&loaded),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_millis(500), actor2.wait_done())
        .await
        .expect("persisted remaining_ms (35ms) should fire without resetting to 60s")
        .unwrap();
    assert_eq!(actor2.output(), json!({"expired": true}));

    // Also verify overdue `due_at_epoch_ms` in the past fires immediately!
    let mut overdue_es = es;
    overdue_es.pending_timers[0].remaining_ms = 60_000.0;
    overdue_es.pending_timers[0].due_at_epoch_ms = Some(1); // epoch 1ms (long past)
    let actor3 = StarnessActor::spawn_instance_from_snapshot(
        &chart,
        HostCallbacks::new(),
        "t-2",
        0,
        overdue_es,
    )
    .unwrap();
    tokio::time::timeout(Duration::from_millis(300), actor3.wait_done())
        .await
        .expect("overdue timer must fire immediately on rehydrate")
        .unwrap();
    assert!(actor3.is_done());

    let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
}

#[tokio::test]
async fn sqlite_restart_persists_pending_delayed_raise_and_allows_cancel() {
    let src = r#"
S = state_space("armed", "fired", "cancelled")
chart = statechart(
    id = "raise_durable",
    initial = S.armed,
    states = {
        S.armed: state(
            entry = [raise_event(event = "BOMB", delay = 60000, id = "bomb_1")],
            on = [
                transition(event = "BOMB", target = S.fired),
                transition(
                    event = "DEFUSE",
                    target = S.cancelled,
                    actions = [cancel_send(id = "bomb_1")],
                ),
            ],
        ),
        S.fired: final_state(output = {"bombed": True}),
        S.cancelled: final_state(output = {"defused": True}),
    },
)
"#;
    let chart = compile_starlark_str("raise_durable.star", src, None).unwrap();
    let db_path = temp_db_path("raise_durable");

    let actor1 = StarnessActor::spawn(&chart, HostCallbacks::new()).unwrap();
    let mut es = actor1.snapshot().await.unwrap();
    actor1.stop().await;
    assert_eq!(es.pending_raises.len(), 1);
    assert_eq!(es.pending_raises[0].event, "BOMB");
    assert_eq!(es.pending_raises[0].send_id.as_deref(), Some("bomb_1"));
    es.pending_raises[0].remaining_ms = 40.0;
    es.pending_raises[0].due_at_epoch_ms = None;

    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    store
        .upsert_instance(&engine_to_instance_snapshot("raise_durable", "r-1", &es))
        .unwrap();
    drop(store);

    // Reload from SQLite -> delayed raise fires in ~40ms!
    let store = SqliteStore::open(db_path.to_str().unwrap()).unwrap();
    let loaded = store.get_instance("raise_durable", "r-1").unwrap().unwrap();
    assert_eq!(loaded.pending_raises.len(), 1);
    let actor2 = StarnessActor::spawn_instance_from_snapshot(
        &chart,
        HostCallbacks::new(),
        "r-1",
        0,
        instance_to_engine_snapshot(&loaded),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_millis(500), actor2.wait_done())
        .await
        .expect("persisted delayed raise should fire after restart")
        .unwrap();
    assert_eq!(actor2.output(), json!({"bombed": true}));

    // Reload another copy with longer remaining time -> DEFUSE cancels the restored raise!
    let mut cancel_es = instance_to_engine_snapshot(&loaded);
    cancel_es.pending_raises[0].remaining_ms = 5000.0;
    let actor3 = StarnessActor::spawn_instance_from_snapshot(
        &chart,
        HostCallbacks::new(),
        "r-2",
        0,
        cancel_es,
    )
    .unwrap();
    actor3.send("DEFUSE").await.unwrap();
    actor3.wait_done().await.unwrap();
    assert_eq!(actor3.output(), json!({"defused": true}));

    let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
}
