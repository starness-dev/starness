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
