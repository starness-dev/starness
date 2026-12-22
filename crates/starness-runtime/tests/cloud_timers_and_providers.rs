//! Integration tests for `CloudTimerScheduler` async post-`invoke` callback ordering
//! (strictly before `KeepAwakeHook` release) and `POST /internal/timers/tick`
//! `next_wake_at_epoch_ms` + single-entry wakeup invariants.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use secrecy::SecretString;
use serde_json::{Value, json};
use starness_runtime::{
    CloudTimerScheduler, HostCallbacks, KeepAwakeHook, ServeDefinition, ServeOptions,
    SimulatedClock, TimerScheduler, bind_serve_listener, serve_charts_http,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

async fn send_http_json(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.map(|v| serde_json::to_vec(v).unwrap()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    if !payload.is_empty() {
        stream.write_all(&payload).await.unwrap();
    }
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let text = String::from_utf8_lossy(&resp);
    let (head, body_str) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let parsed: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
    (status, parsed)
}

#[derive(Debug)]
struct RecordingKeepAwake {
    timeline: Arc<Mutex<Vec<String>>>,
    released: Arc<Notify>,
}

impl KeepAwakeHook for RecordingKeepAwake {
    fn acquire(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.timeline
                .lock()
                .unwrap()
                .push("keep_awake:acquire".to_owned());
        })
    }

    fn release(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.timeline
                .lock()
                .unwrap()
                .push("keep_awake:release".to_owned());
            self.released.notify_waiters();
        })
    }
}

#[tokio::test]
async fn cloud_timer_callback_completes_before_keep_awake_releases_and_tick_wakes_once() {
    let timeline: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let released = Arc::new(Notify::new());

    // Mock HTTP callback receiver for `CloudTimerScheduler`.
    let cb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cb_addr = cb_listener.local_addr().unwrap();
    let cb_timeline = Arc::clone(&timeline);
    let cb_payloads: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let cb_payloads_srv = Arc::clone(&cb_payloads);
    let cb_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = cb_listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 16384];
            let Ok(n) = sock.read(&mut buf).await else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
            let (head, body_str) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
            let parsed: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
            // Add a small deliberate delay before responding to prove `serve` awaits
            // `CloudTimerScheduler::flush()` instead of racing keep-awake release.
            tokio::time::sleep(Duration::from_millis(25)).await;
            let action = parsed["action"].as_str().unwrap_or("unknown");
            cb_timeline
                .lock()
                .unwrap()
                .push(format!("timer_callback:{action}"));
            cb_payloads_srv
                .lock()
                .unwrap()
                .push((head.to_owned(), parsed));
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let star_src = r#"
S = state_space("working", "cooldown", "done")
chart = statechart(
    id = "post_invoke_timer",
    initial = S.working,
    context = {"entries": 0},
    states = {
        S.working: state(
            invoke = [invoke(
                id = "job",
                src = "slow_job",
                on_done = S.cooldown,
            )],
        ),
        S.cooldown: state(
            entry = [assign(lambda ctx, _ev: {"entries": ctx["entries"] + 1})],
            after = [after(delay = 45000, target = S.done)],
        ),
        S.done: final_state(),
    },
)
"#;
    let compiled =
        starness_starlark::compile_starlark_str("post_invoke_timer.star", star_src, None)
            .expect("compile chart");

    let job_gate = Arc::new(Notify::new());
    let job_started = Arc::new(Notify::new());
    let gate_clone = Arc::clone(&job_gate);
    let started_clone = Arc::clone(&job_started);
    let callbacks = HostCallbacks::with_builtins().on_async_service(
        "slow_job",
        move |_exec, _ctx, _input| {
            let gate = Arc::clone(&gate_clone);
            let started = Arc::clone(&started_clone);
            async move {
                started.notify_waiters();
                gate.notified().await;
                Ok(json!({"ok": true}))
            }
        },
    );

    let sim_clock = Arc::new(SimulatedClock::with_wall_epoch_ms(1_000_000));
    let scheduler = Arc::new(CloudTimerScheduler::new(
        format!("http://{cb_addr}/v1/internal/timers"),
        Some(SecretString::from("st_sp_timer_secret".to_owned())),
    ));
    let keep_awake = Arc::new(RecordingKeepAwake {
        timeline: Arc::clone(&timeline),
        released: Arc::clone(&released),
    });

    let shutdown = Arc::new(Notify::new());
    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();

    let serve_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart: compiled,
            callbacks,
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            clock: Some(Arc::clone(&sim_clock) as Arc<dyn starness_runtime::EngineClock>),
            timer_scheduler: Some(Arc::clone(&scheduler) as Arc<dyn TimerScheduler>),
            keep_awake: Some(keep_awake),
            keep_awake_renew_interval: Some(Duration::from_secs(30)),
            ..ServeOptions::default()
        },
    ));

    // Create instance -> enters `working` and starts `slow_job`.
    let started_fut = job_started.notified();
    let (st_create, created) = send_http_json(
        addr,
        "POST",
        "/machines/post_invoke_timer/instances",
        Some(&json!({"id": "inst-1"})),
    )
    .await;
    assert_eq!(st_create, 201, "create failed: {created}");
    tokio::time::timeout(Duration::from_secs(5), started_fut)
        .await
        .expect("invoke should start");

    // Let `slow_job` finish -> transitions to `cooldown` with 45s `WallEpochMs` timer.
    let released_fut = released.notified();
    job_gate.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), released_fut)
        .await
        .expect("keep-awake should release after callback completes");

    // Verify strict ordering: acquire -> timer_callback:schedule -> release.
    let events = timeline.lock().unwrap().clone();
    let acq_idx = events
        .iter()
        .position(|e| e == "keep_awake:acquire")
        .expect("keep_awake:acquire missing");
    let cb_idx = events
        .iter()
        .position(|e| e == "timer_callback:schedule")
        .expect("timer_callback:schedule missing");
    let rel_idx = events
        .iter()
        .position(|e| e == "keep_awake:release")
        .expect("keep_awake:release missing");
    assert!(
        acq_idx < cb_idx && cb_idx < rel_idx,
        "timer callback MUST complete strictly before keep_awake release; timeline={events:?}"
    );

    // Verify callback HTTP request headers & payload.
    let recorded = cb_payloads.lock().unwrap().clone();
    assert!(!recorded.is_empty());
    let (head, payload) = &recorded[0];
    assert!(
        head.starts_with("PUT /v1/internal/timers "),
        "unexpected callback method/path:\n{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer st_sp_timer_secret"),
        "missing bearer token on timer callback:\n{head}"
    );
    assert_eq!(payload["action"], "schedule");
    assert_eq!(payload["machine"], "post_invoke_timer");
    assert_eq!(payload["instance_id"], "inst-1");
    assert_eq!(payload["due_at_epoch_ms"], 1_045_000);
    assert_eq!(payload["next_wake_at_epoch_ms"], 1_045_000);

    // Early tick before 45s: nothing due, returns `next_wake_at_epoch_ms: 1_045_000`.
    let (st_early, early) = send_http_json(addr, "POST", "/internal/timers/tick", None).await;
    assert_eq!(st_early, 200);
    assert_eq!(early["checked"], 0);
    assert_eq!(early["woken"], 0);
    assert_eq!(early["failed"], 0);
    assert_eq!(early["next_wake_at_epoch_ms"], 1_045_000);

    // Advance past 45s and tick: wakes instance, completes, returns `next_wake_at_epoch_ms: null`.
    sim_clock.advance_ms(46_000.0);
    let (st_due, due) = send_http_json(addr, "POST", "/internal/timers/tick", None).await;
    assert_eq!(st_due, 200);
    assert_eq!(due["checked"], 1);
    assert_eq!(due["woken"], 1);
    assert_eq!(due["failed"], 0);
    assert_eq!(due["next_wake_at_epoch_ms"], Value::Null);

    // Verify `entry` counter equals 1 (no duplicate entry action on wake).
    let (st_get, inst) = send_http_json(
        addr,
        "GET",
        "/machines/post_invoke_timer/instances/inst-1",
        None,
    )
    .await;
    assert_eq!(st_get, 200);
    assert_eq!(inst["status"], "completed");
    assert_eq!(inst["context"]["entries"], 1);

    shutdown.notify_waiters();
    serve_task.await.unwrap().unwrap();
    cb_task.abort();
}

#[derive(Clone, Copy)]
enum FailingCallbackMode {
    Http500,
    StallBeyondTimeout,
}

async fn run_failing_callback_release_scenario(mode: FailingCallbackMode) {
    let timeline: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let released = Arc::new(Notify::new());
    let cb_hit = Arc::new(Notify::new());

    let cb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cb_addr = cb_listener.local_addr().unwrap();
    let cb_hit_srv = Arc::clone(&cb_hit);
    let cb_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = cb_listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 16384];
            let Ok(n) = sock.read(&mut buf).await else {
                continue;
            };
            if n == 0 {
                continue;
            }
            cb_hit_srv.notify_waiters();
            match mode {
                FailingCallbackMode::Http500 => {
                    let resp =
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
                FailingCallbackMode::StallBeyondTimeout => {
                    tokio::spawn(async move {
                        let _keep_open = sock;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    });
                }
            }
        }
    });

    let star_src = r#"
S = state_space("working", "cooldown", "done")
chart = statechart(
    id = "failing_cb_timer",
    initial = S.working,
    states = {
        S.working: state(
            invoke = [invoke(
                id = "job",
                src = "slow_job",
                on_done = S.cooldown,
            )],
        ),
        S.cooldown: state(
            after = [after(delay = 30000, target = S.done)],
        ),
        S.done: final_state(),
    },
)
"#;
    let compiled =
        starness_starlark::compile_starlark_str("failing_cb_timer.star", star_src, None)
            .expect("compile chart");

    let job_gate = Arc::new(Notify::new());
    let job_started = Arc::new(Notify::new());
    let gate_clone = Arc::clone(&job_gate);
    let started_clone = Arc::clone(&job_started);
    let callbacks = HostCallbacks::with_builtins().on_async_service(
        "slow_job",
        move |_exec, _ctx, _input| {
            let gate = Arc::clone(&gate_clone);
            let started = Arc::clone(&started_clone);
            async move {
                started.notify_waiters();
                gate.notified().await;
                Ok(json!({"ok": true}))
            }
        },
    );

    let sim_clock = Arc::new(SimulatedClock::with_wall_epoch_ms(2_000_000));
    let scheduler = Arc::new(
        CloudTimerScheduler::new(format!("http://{cb_addr}/v1/internal/timers"), None)
            .with_timeout(Duration::from_millis(120)),
    );
    let keep_awake = Arc::new(RecordingKeepAwake {
        timeline: Arc::clone(&timeline),
        released: Arc::clone(&released),
    });

    let shutdown = Arc::new(Notify::new());
    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();

    let serve_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart: compiled,
            callbacks,
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            clock: Some(Arc::clone(&sim_clock) as Arc<dyn starness_runtime::EngineClock>),
            timer_scheduler: Some(Arc::clone(&scheduler) as Arc<dyn TimerScheduler>),
            keep_awake: Some(keep_awake),
            keep_awake_renew_interval: Some(Duration::from_secs(30)),
            ..ServeOptions::default()
        },
    ));

    let started_fut = job_started.notified();
    let (st_create, created) = send_http_json(
        addr,
        "POST",
        "/machines/failing_cb_timer/instances",
        Some(&json!({"id": "inst-fail"})),
    )
    .await;
    assert_eq!(st_create, 201, "create failed: {created}");
    tokio::time::timeout(Duration::from_secs(5), started_fut)
        .await
        .expect("invoke should start");

    let cb_hit_fut = cb_hit.notified();
    let released_fut = released.notified();
    job_gate.notify_waiters();

    tokio::time::timeout(Duration::from_secs(2), cb_hit_fut)
        .await
        .expect("callback server should receive PUT");
    tokio::time::timeout(Duration::from_secs(2), released_fut)
        .await
        .expect("keep-awake must still release after callback failure or timeout");

    let events = timeline.lock().unwrap().clone();
    assert!(
        events.iter().any(|e| e == "keep_awake:acquire")
            && events.iter().any(|e| e == "keep_awake:release"),
        "expected acquire and release events, got {events:?}"
    );

    shutdown.notify_waiters();
    serve_task.await.unwrap().unwrap();
    cb_task.abort();
}

#[tokio::test]
async fn cloud_timer_callback_http_500_releases_keep_awake_cleanly() {
    run_failing_callback_release_scenario(FailingCallbackMode::Http500).await;
}

#[tokio::test]
async fn cloud_timer_callback_timeout_releases_keep_awake_cleanly() {
    run_failing_callback_release_scenario(FailingCallbackMode::StallBeyondTimeout).await;
}

#[tokio::test]
async fn multi_instance_next_wake_at_epoch_ms_tracks_earliest_and_advances() {
    let cb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cb_addr = cb_listener.local_addr().unwrap();
    let cb_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cb_payloads_srv = Arc::clone(&cb_payloads);
    let cb_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = cb_listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 16384];
            let Ok(n) = sock.read(&mut buf).await else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
            let (_, body_str) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
            let parsed: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
            // Brief delay verifies synchronous HTTP paths await `timer_scheduler.flush()`.
            tokio::time::sleep(Duration::from_millis(20)).await;
            cb_payloads_srv.lock().unwrap().push(parsed);
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let star_src = r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "multi_timer",
    initial = S.waiting,
    states = {
        S.waiting: state(
            after = [after(delay = 30000, target = S.done)],
        ),
        S.done: final_state(),
    },
)
"#;
    let compiled =
        starness_starlark::compile_starlark_str("multi_timer.star", star_src, None)
            .expect("compile chart");

    let sim_clock = Arc::new(SimulatedClock::with_wall_epoch_ms(1_000_000));
    let scheduler = Arc::new(CloudTimerScheduler::new(
        format!("http://{cb_addr}/v1/internal/timers"),
        None,
    ));

    let shutdown = Arc::new(Notify::new());
    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();

    let serve_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart: compiled,
            callbacks: HostCallbacks::with_builtins(),
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            clock: Some(Arc::clone(&sim_clock) as Arc<dyn starness_runtime::EngineClock>),
            timer_scheduler: Some(Arc::clone(&scheduler) as Arc<dyn TimerScheduler>),
            ..ServeOptions::default()
        },
    ));

    // Instance 1 created at t=1_000_000 -> due at 1_030_000.
    let (st1, _) = send_http_json(
        addr,
        "POST",
        "/machines/multi_timer/instances",
        Some(&json!({"id": "inst-early"})),
    )
    .await;
    assert_eq!(st1, 201);
    {
        let payloads = cb_payloads.lock().unwrap();
        assert_eq!(payloads.len(), 1, "initial create must flush timer callback");
        assert_eq!(payloads[0]["action"], "schedule");
        assert_eq!(payloads[0]["instance_id"], "inst-early");
        assert_eq!(payloads[0]["due_at_epoch_ms"], 1_030_000);
        assert_eq!(payloads[0]["next_wake_at_epoch_ms"], 1_030_000);
    }

    // Advance clock to t=1_010_000 and create Instance 2 -> due at 1_040_000.
    sim_clock.advance_ms(10_000.0);
    let (st2, _) = send_http_json(
        addr,
        "POST",
        "/machines/multi_timer/instances",
        Some(&json!({"id": "inst-late"})),
    )
    .await;
    assert_eq!(st2, 201);
    {
        let payloads = cb_payloads.lock().unwrap();
        assert_eq!(payloads.len(), 2, "second create must flush timer callback");
        assert_eq!(payloads[1]["action"], "schedule");
        assert_eq!(payloads[1]["instance_id"], "inst-late");
        assert_eq!(payloads[1]["due_at_epoch_ms"], 1_040_000);
        // Earliest deadline across both instances remains 1_030_000.
        assert_eq!(payloads[1]["next_wake_at_epoch_ms"], 1_030_000);
    }

    // Tick before either is due returns the earliest deadline (1_030_000).
    let (st_early, early_tick) = send_http_json(addr, "POST", "/internal/timers/tick", None).await;
    assert_eq!(st_early, 200);
    assert_eq!(early_tick["checked"], 0);
    assert_eq!(early_tick["woken"], 0);
    assert_eq!(early_tick["next_wake_at_epoch_ms"], 1_030_000);

    // Advance past inst-early (1_035_000) and tick -> wakes inst-early, advances next wake to 1_040_000.
    sim_clock.advance_ms(25_000.0);
    let (st_mid, mid_tick) = send_http_json(addr, "POST", "/internal/timers/tick", None).await;
    assert_eq!(st_mid, 200);
    assert_eq!(mid_tick["checked"], 1);
    assert_eq!(mid_tick["woken"], 1);
    assert_eq!(mid_tick["next_wake_at_epoch_ms"], 1_040_000);
    {
        let payloads = cb_payloads.lock().unwrap();
        let cancel_early = payloads
            .iter()
            .find(|p| p["action"] == "cancel" && p["instance_id"] == "inst-early")
            .expect("expected cancel callback for inst-early");
        assert_eq!(cancel_early["next_wake_at_epoch_ms"], 1_040_000);
    }

    // Cancel inst-late -> callback and tick both advance next_wake_at_epoch_ms to null.
    let (st_del, _) = send_http_json(
        addr,
        "DELETE",
        "/machines/multi_timer/instances/inst-late",
        None,
    )
    .await;
    assert_eq!(st_del, 200);
    {
        let payloads = cb_payloads.lock().unwrap();
        let cancel_late = payloads
            .iter()
            .find(|p| p["action"] == "cancel" && p["instance_id"] == "inst-late")
            .expect("expected cancel callback for inst-late after DELETE");
        assert_eq!(cancel_late["next_wake_at_epoch_ms"], Value::Null);
    }

    let (st_empty, empty_tick) = send_http_json(addr, "POST", "/internal/timers/tick", None).await;
    assert_eq!(st_empty, 200);
    assert_eq!(empty_tick["checked"], 0);
    assert_eq!(empty_tick["woken"], 0);
    assert_eq!(empty_tick["next_wake_at_epoch_ms"], Value::Null);

    shutdown.notify_waiters();
    serve_task.await.unwrap().unwrap();
    cb_task.abort();
}

#[test]
fn serve_instance_creation_preflights_implicit_and_explicit_secrets_before_entering_initial_state() {
    use starness_runtime::builtins::llm::AI_GATEWAY_URL_ENV;
    use starness_runtime::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mock_kc = std::env::temp_dir().join(format!(
        "starness_serve_preflight_kc_{}_{nanos}.json",
        std::process::id()
    ));

    let prev_kc = std::env::var(KEYCHAIN_MOCK_FILE_ENV).ok();
    let prev_gw = std::env::var(AI_GATEWAY_URL_ENV).ok();
    let prev_ts = std::env::var("TYPESAFE_API_KEY").ok();
    let prev_lin = std::env::var("LINEAR_API_KEY").ok();

    struct RestoreEnv {
        entries: Vec<(&'static str, Option<String>)>,
        mock_kc: std::path::PathBuf,
    }
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            unsafe {
                for (k, v) in &self.entries {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
            let _ = std::fs::remove_file(&self.mock_kc);
        }
    }
    let _restore = RestoreEnv {
        entries: vec![
            (KEYCHAIN_MOCK_FILE_ENV, prev_kc),
            (AI_GATEWAY_URL_ENV, prev_gw),
            ("TYPESAFE_API_KEY", prev_ts),
            ("LINEAR_API_KEY", prev_lin),
        ],
        mock_kc: mock_kc.clone(),
    };

    unsafe {
        std::env::set_var(KEYCHAIN_MOCK_FILE_ENV, &mock_kc);
        std::env::remove_var(AI_GATEWAY_URL_ENV);
        std::env::remove_var("TYPESAFE_API_KEY");
        std::env::remove_var("LINEAR_API_KEY");
    }

    let implicit_src = r#"
load("@starness/decide", "jev", "invoke_decision", "noul")

S = state_space("wait", "triage", "done")
chart = statechart(
    id = "preflight_implicit",
    initial = S.wait,
    states = {
        S.wait: state(on = [transition(event = "GO", target = S.triage)]),
        S.triage: state(
            invoke = [invoke_decision(
                provider = jev(),
                evidence = "hello",
                questions = {"ok": noul("ok?")},
                on_done = S.done,
            )],
        ),
        S.done: final_state(),
    },
)
"#;
    let explicit_src = r#"
load("@starness/decide", "jev", "invoke_decision", "noul")
load("@starness/secrets", "secret")

S = state_space("wait", "triage", "done")
chart = statechart(
    id = "preflight_explicit",
    initial = S.wait,
    states = {
        S.wait: state(on = [transition(event = "GO", target = S.triage)]),
        S.triage: state(
            invoke = [invoke_decision(
                provider = jev(),
                evidence = {"token": secret("LINEAR_API_KEY")},
                questions = {"ok": noul("ok?")},
                on_done = S.done,
            )],
        ),
        S.done: final_state(),
    },
)
"#;
    let compiled_imp =
        starness_starlark::compile_starlark_str("preflight_implicit.star", implicit_src, None)
            .expect("compile implicit chart");
    let compiled_exp =
        starness_starlark::compile_starlark_str("preflight_explicit.star", explicit_src, None)
            .expect("compile explicit chart");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let shutdown = Arc::new(Notify::new());
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let serve_task = tokio::spawn(serve_charts_http(
            vec![
                ServeDefinition {
                    chart: compiled_imp,
                    callbacks: HostCallbacks::with_builtins(),
                    ui_sheet: None,
                },
                ServeDefinition {
                    chart: compiled_exp,
                    callbacks: HostCallbacks::with_builtins(),
                    ui_sheet: None,
                },
            ],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                ..ServeOptions::default()
            },
        ));

        // 1. Direct mode: missing TYPESAFE_API_KEY fails fast before entering `wait`.
        let (st_direct, body_direct) = send_http_json(
            addr,
            "POST",
            "/machines/preflight_implicit/instances",
            Some(&json!({"id": "inst-direct"})),
        )
        .await;
        assert_eq!(st_direct, 412, "expected 412 in direct mode: {body_direct}");
        let err_direct = body_direct["error"].as_str().unwrap_or("");
        assert!(
            err_direct.contains("TYPESAFE_API_KEY") && err_direct.contains("implicit provider key"),
            "unexpected error: {err_direct}"
        );

        // 2. Gateway mode: implicit TYPESAFE_API_KEY passes pre-flight and enters `wait`.
        unsafe {
            std::env::set_var(AI_GATEWAY_URL_ENV, "http://127.0.0.1:1/gw");
        }
        let (st_gw_imp, body_gw_imp) = send_http_json(
            addr,
            "POST",
            "/machines/preflight_implicit/instances",
            Some(&json!({"id": "inst-gw-ok"})),
        )
        .await;
        assert_eq!(st_gw_imp, 201, "expected 201 in gateway mode: {body_gw_imp}");

        // 3. Gateway mode: explicit LINEAR_API_KEY still fails fast before entering `wait`.
        let (st_gw_exp, body_gw_exp) = send_http_json(
            addr,
            "POST",
            "/machines/preflight_explicit/instances",
            Some(&json!({"id": "inst-gw-exp"})),
        )
        .await;
        assert_eq!(st_gw_exp, 412, "expected 412 for missing explicit secret: {body_gw_exp}");
        let err_gw_exp = body_gw_exp["error"].as_str().unwrap_or("");
        assert!(
            err_gw_exp.contains("LINEAR_API_KEY")
                && err_gw_exp.contains("explicit secret")
                && !err_gw_exp.contains("TYPESAFE_API_KEY"),
            "unexpected gateway explicit error: {err_gw_exp}"
        );

        shutdown.notify_waiters();
        serve_task.await.unwrap().unwrap();
    });
}
