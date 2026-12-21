use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use secrecy::SecretString;
use serde_json::{Value, json};
use starness_ir::UiViewSheet;
use starness_runtime::{
    AuthAction, AuthError, AuthIdentity, AuthRequest, BearerTokenAuthenticator, BlobRef,
    HostCallbacks, ServeAuthenticator, ServeDefinition, ServeOptions, SimulatedClock,
    bind_serve_listener, serve_charts_http,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Notify;

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "starness-{prefix}-{}-{ts}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct ScopedRoleAuthenticator {
    admin: BearerTokenAuthenticator,
    readonly: BearerTokenAuthenticator,
}

impl ScopedRoleAuthenticator {
    fn new(admin_token: &str, readonly_token: &str) -> Self {
        Self {
            admin: BearerTokenAuthenticator::from_str_secret(admin_token),
            readonly: BearerTokenAuthenticator::from_str_secret(readonly_token),
        }
    }
}

impl ServeAuthenticator for ScopedRoleAuthenticator {
    fn authenticate(&self, req: &AuthRequest<'_>) -> Result<AuthIdentity, AuthError> {
        if let Ok(id) = self.admin.authenticate(req) {
            return Ok(id);
        }
        if self.readonly.authenticate(req).is_ok() {
            return match req.action {
                AuthAction::Read => Ok(AuthIdentity {
                    subject: "readonly".to_owned(),
                }),
                _ => Err(AuthError::Forbidden(
                    "readonly token cannot mutate instances".to_owned(),
                )),
            };
        }
        Err(AuthError::Unauthorized(
            "missing or invalid bearer token".to_owned(),
        ))
    }
}

fn compile_inline(name: &str, src: &str) -> starness_starlark::CompiledChart {
    starness_starlark::compile_starlark_str(name, src, None).expect("compile inline starlark")
}

async fn http_request_close(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.expect("connect test server");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty()
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.expect("write head");
    if !body.is_empty() {
        stream.write_all(body).await.expect("write body");
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read response");
    parse_raw_http_response(&raw)
}

fn parse_raw_http_response(raw: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = std::str::from_utf8(&raw[..sep]).expect("utf8 response headers");
    let body = raw[sep + 4..].to_vec();
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code token")
        .parse()
        .expect("numeric status code");
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    (status, headers, body)
}

fn encode_chunks(chunks: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in chunks {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

#[tokio::test]
async fn chunked_post_create_and_events_succeed_and_16_mib_limit_returns_413() {
    let chart = compile_inline(
        "chunk_flow.star",
        r#"
Ctx = record(count = field(int, 0), tag = field(str, "init"))
S = state_space("waiting", "done")
chart = statechart(
    id = "chunk_flow",
    initial = S.waiting,
    context = Ctx(),
    states = {
        S.waiting: state(
            on = [
                transition(
                    event = "BUMP",
                    target = S.waiting,
                    assign = lambda ctx, ev: update(ctx, count = ctx.count + ev["delta"], tag = ev["tag"]),
                ),
                transition(event = "FINISH", target = S.done),
            ],
        ),
        S.done: final_state(),
    },
)
"#,
    );

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart,
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            authenticator: Some(Arc::new(BearerTokenAuthenticator::new(SecretString::from(
                "tok-chunked".to_owned(),
            )))),
            ..ServeOptions::default()
        },
    ));

    let create_chunks = encode_chunks(&[
        br#"{"id":"chk-1","#,
        br#""context":{"count":10,"#,
        br#""tag":"seeded"}}"#,
    ]);
    let mut s1 = TcpStream::connect(addr).await.unwrap();
    s1.write_all(
        b"POST /machines/chunk_flow/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-chunked\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    s1.write_all(&create_chunks).await.unwrap();
    let mut r1 = Vec::new();
    s1.read_to_end(&mut r1).await.unwrap();
    let (st1, _, body1) = parse_raw_http_response(&r1);
    assert_eq!(st1, 201);
    let snap1: Value = serde_json::from_slice(&body1).unwrap();
    assert_eq!(snap1["id"], "chk-1");
    assert_eq!(snap1["context"]["count"], 10);
    assert_eq!(snap1["context"]["tag"], "seeded");

    let event_chunks = encode_chunks(&[
        br#"{"type":"BUMP","#,
        br#""delta":5,"#,
        br#""tag":"updated"}"#,
    ]);
    let mut s2 = TcpStream::connect(addr).await.unwrap();
    s2.write_all(
        b"POST /machines/chunk_flow/instances/chk-1/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-chunked\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    s2.write_all(&event_chunks).await.unwrap();
    let mut r2 = Vec::new();
    s2.read_to_end(&mut r2).await.unwrap();
    let (st2, _, body2) = parse_raw_http_response(&r2);
    assert_eq!(st2, 200);
    let snap2: Value = serde_json::from_slice(&body2).unwrap();
    assert_eq!(snap2["context"]["count"], 15);
    assert_eq!(snap2["context"]["tag"], "updated");

    let mut huge = TcpStream::connect(addr).await.unwrap();
    huge.write_all(
        b"POST /machines/chunk_flow/instances/chk-1/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-chunked\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
    )
    .await
    .unwrap();
    let one_mib = vec![b'x'; 1024 * 1024];
    let chunk_prefix = format!("{:x}\r\n", one_mib.len());
    for _ in 0..17 {
        if huge.write_all(chunk_prefix.as_bytes()).await.is_err() {
            break;
        }
        if huge.write_all(&one_mib).await.is_err() {
            break;
        }
        if huge.write_all(b"\r\n").await.is_err() {
            break;
        }
    }
    let mut huge_buf = vec![0_u8; 4096];
    let read_n = tokio::time::timeout(Duration::from_secs(5), huge.read(&mut huge_buf))
        .await
        .expect("413 response before timeout")
        .unwrap();
    let (huge_status, _, _) = parse_raw_http_response(&huge_buf[..read_n]);
    assert_eq!(huge_status, 413);

    let (health_st, _, _) = http_request_close(
        addr,
        "GET",
        "/health",
        &[("Authorization", "Bearer tok-chunked")],
        &[],
    )
    .await;
    assert_eq!(health_st, 200);

    shutdown.notify_waiters();
    server_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn pre_body_401_and_403_reject_without_reading_large_chunked_stream() {
    let chart = compile_inline(
        "auth_gate.star",
        r#"
S = state_space("idle")
chart = statechart(id = "auth_gate", initial = S.idle, states = {S.idle: state()})
"#,
    );

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart,
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            authenticator: Some(Arc::new(ScopedRoleAuthenticator::new(
                "tok-admin",
                "tok-readonly",
            ))),
            ..ServeOptions::default()
        },
    ));

    let mut s_401 = TcpStream::connect(addr).await.unwrap();
    s_401
        .write_all(
            b"POST /machines/auth_gate/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
    let mut buf_401 = vec![0_u8; 2048];
    let n_401 = tokio::time::timeout(Duration::from_millis(500), s_401.read(&mut buf_401))
        .await
        .expect("401 returned before reading any chunked body")
        .unwrap();
    let (st_401, hdrs_401, _) = parse_raw_http_response(&buf_401[..n_401]);
    assert_eq!(st_401, 401);
    assert!(
        hdrs_401
            .iter()
            .any(|(k, v)| k == "www-authenticate" && v.contains("Bearer")),
        "missing WWW-Authenticate header: {hdrs_401:?}"
    );
    drop(s_401);

    let mut s_403 = TcpStream::connect(addr).await.unwrap();
    s_403
        .write_all(
            b"POST /machines/auth_gate/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-readonly\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
    let mut buf_403 = vec![0_u8; 2048];
    let n_403 = tokio::time::timeout(Duration::from_millis(500), s_403.read(&mut buf_403))
        .await
        .expect("403 returned before reading any chunked body")
        .unwrap();
    let (st_403, _, _) = parse_raw_http_response(&buf_403[..n_403]);
    assert_eq!(st_403, 403);
    drop(s_403);

    shutdown.notify_waiters();
    server_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn health_redacts_unauthenticated_and_reports_invokes_disk_bytes_and_earliest_wake() {
    let dir = TempTestDir::new("health-telemetry");
    let db_path = dir.path().join("telemetry.db");
    let clock = Arc::new(SimulatedClock::with_wall_epoch_ms(1_700_000_000_000));

    let work_chart = compile_inline(
        "worker.star",
        r#"
S = state_space("busy", "done")
chart = statechart(
    id = "worker",
    initial = S.busy,
    states = {
        S.busy: state(
            invoke = invoke(src = "hold_invoke", on_done = S.done),
        ),
        S.done: final_state(),
    },
)
"#,
    );
    let timer_chart = compile_inline(
        "sleeper.star",
        r#"
S = state_space("sleeping", "awake")
chart = statechart(
    id = "sleeper",
    initial = S.sleeping,
    states = {
        S.sleeping: state(after = [after(delay = 60000, target = S.awake)]),
        S.awake: final_state(),
    },
)
"#,
    );

    let invoke_started = Arc::new(Notify::new());
    let release_invoke = Arc::new(Notify::new());
    let started_clone = Arc::clone(&invoke_started);
    let release_clone = Arc::clone(&release_invoke);
    let work_callbacks =
        HostCallbacks::new().on_async_service("hold_invoke", move |_exec, _ctx, _input| {
            let started = Arc::clone(&started_clone);
            let release = Arc::clone(&release_clone);
            Box::pin(async move {
                started.notify_waiters();
                release.notified().await;
                Ok(json!({"done": true}))
            })
        });

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        vec![
            ServeDefinition {
                chart: work_chart,
                callbacks: work_callbacks,
                ui_sheet: None,
            },
            ServeDefinition {
                chart: timer_chart,
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            },
        ],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            db: db_path.to_string_lossy().into_owned(),
            shutdown: Some(Arc::clone(&shutdown)),
            clock: Some(clock),
            authenticator: Some(Arc::new(BearerTokenAuthenticator::from_str_secret(
                "tok-telemetry",
            ))),
            ..ServeOptions::default()
        },
    ));

    let auth = ("Authorization", "Bearer tok-telemetry");

    let (unauth_st, _, unauth_body) = http_request_close(addr, "GET", "/health", &[], &[]).await;
    assert_eq!(unauth_st, 200);
    let unauth_json: Value = serde_json::from_slice(&unauth_body).unwrap();
    assert_eq!(unauth_json, json!({"ok": true}));

    let started_wait = invoke_started.notified();
    let (w_st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/worker/instances",
        &[auth, ("Content-Type", "application/json")],
        br#"{"id":"w-1"}"#,
    )
    .await;
    assert_eq!(w_st, 201);
    tokio::time::timeout(Duration::from_secs(2), started_wait)
        .await
        .expect("invoke started");

    let (s_st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/sleeper/instances",
        &[auth, ("Content-Type", "application/json")],
        br#"{"id":"s-1"}"#,
    )
    .await;
    assert_eq!(s_st, 201);

    let payload_bytes = vec![b'B'; 8192];
    let (f_st, _, f_body) = http_request_close(
        addr,
        "POST",
        "/machines/sleeper/instances/s-1/files",
        &[auth, ("X-Filename", "payload.bin")],
        &payload_bytes,
    )
    .await;
    assert_eq!(f_st, 201);
    let uploaded: BlobRef = serde_json::from_slice(&f_body).unwrap();
    assert_eq!(uploaded.size, 8192);

    let (h_st, _, h_body) = http_request_close(addr, "GET", "/health", &[auth], &[]).await;
    assert_eq!(h_st, 200);
    let h_json: Value = serde_json::from_slice(&h_body).unwrap();
    assert_eq!(h_json["ok"], true);
    assert_eq!(h_json["in_flight_invokes"], 1);
    assert!(
        h_json["disk_used_bytes"].as_u64().unwrap_or(0) > 8192,
        "expected SQLite + .blobs/ bytes > 8192, got: {h_json}"
    );
    assert_eq!(h_json["next_wake_at_epoch_ms"], json!(1_700_000_060_000_i64));

    release_invoke.notify_waiters();
    let (c_st, _, _) = http_request_close(
        addr,
        "DELETE",
        "/machines/sleeper/instances/s-1",
        &[auth],
        &[],
    )
    .await;
    assert_eq!(c_st, 200);

    let mut settled_zero = false;
    for _ in 0..40 {
        let (_, _, b) = http_request_close(addr, "GET", "/health", &[auth], &[]).await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        if v["in_flight_invokes"] == 0 && v["next_wake_at_epoch_ms"].is_null() {
            settled_zero = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(settled_zero, "expected in_flight_invokes == 0 and next_wake_at_epoch_ms == null");

    shutdown.notify_waiters();
    server_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn hot_reload_swaps_star_definitions_preserves_live_parked_and_blobs_and_rolls_back_errors() {
    let dir = TempTestDir::new("hot-reload");
    let db_path = dir.path().join("reload.db");
    let workflows_dir = dir.path().join("workflows");
    std::fs::create_dir_all(&workflows_dir).unwrap();

    let v1_star = r#"
S = state_space("parked", "running", "done")
chart = statechart(
    id = "pipeline",
    initial = S.parked,
    context = {"rev": 1},
    states = {
        S.parked: state(
            on = [
                transition(event = "RUN", target = S.running),
                transition(event = "APPROVE", target = S.done),
            ],
        ),
        S.running: state(
            invoke = invoke(src = "async_step", on_done = S.done),
        ),
        S.done: final_state(),
    },
)
"#;
    let v1_ui = r#"{
  "machine": "pipeline",
  "views": {
    "parked": {
      "root": "card",
      "elements": {
        "card": { "type": "Card", "props": { "title": "Pipeline v1" } }
      }
    }
  }
}"#;
    let star_file = workflows_dir.join("pipeline.star");
    let ui_file = workflows_dir.join("pipeline.ui.json");
    std::fs::write(&star_file, v1_star).unwrap();
    std::fs::write(&ui_file, v1_ui).unwrap();

    let compiled_v1 = starness_starlark::compile_starlark_file(&star_file, None).unwrap();
    let sheet_v1 = UiViewSheet::from_json_str(v1_ui).unwrap();

    let step_started = Arc::new(Notify::new());
    let step_release = Arc::new(Notify::new());
    let st_clone = Arc::clone(&step_started);
    let rel_clone = Arc::clone(&step_release);
    let callbacks =
        HostCallbacks::with_builtins().on_async_service("async_step", move |_exec, _ctx, _in| {
            let st = Arc::clone(&st_clone);
            let rel = Arc::clone(&rel_clone);
            Box::pin(async move {
                st.notify_waiters();
                rel.notified().await;
                Ok(json!({"step": "finished"}))
            })
        });

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart: compiled_v1,
            callbacks,
            ui_sheet: Some(sheet_v1),
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            db: db_path.to_string_lossy().into_owned(),
            shutdown: Some(Arc::clone(&shutdown)),
            reload_paths: vec![workflows_dir.clone()],
            authenticator: Some(Arc::new(BearerTokenAuthenticator::from_str_secret(
                "tok-reload",
            ))),
            ..ServeOptions::default()
        },
    ));
    let auth = ("Authorization", "Bearer tok-reload");

    let (st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/pipeline/instances",
        &[auth, ("Content-Type", "application/json")],
        br#"{"id":"parked-1"}"#,
    )
    .await;
    assert_eq!(st, 201);

    let (blob_st, _, blob_body) = http_request_close(
        addr,
        "POST",
        "/machines/pipeline/instances/parked-1/files",
        &[auth, ("X-Filename", "note.txt")],
        b"blob-survives-reload",
    )
    .await;
    assert_eq!(blob_st, 201);
    let blob_ref: BlobRef = serde_json::from_slice(&blob_body).unwrap();

    let (st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/pipeline/instances",
        &[auth, ("Content-Type", "application/json")],
        br#"{"id":"active-1"}"#,
    )
    .await;
    assert_eq!(st, 201);
    let started_fut = step_started.notified();
    let (ev_st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/pipeline/instances/active-1/events/RUN",
        &[auth],
        &[],
    )
    .await;
    assert_eq!(ev_st, 200);
    tokio::time::timeout(Duration::from_secs(2), started_fut)
        .await
        .expect("active-1 entered async_step");

    let (bad_json_st, _, _) = http_request_close(
        addr,
        "POST",
        "/reload",
        &[auth, ("Content-Type", "application/json")],
        b"{not-json",
    )
    .await;
    assert_eq!(bad_json_st, 400);

    std::fs::write(&star_file, "def broken(:\n").unwrap();
    let (syn_st, _, syn_body) = http_request_close(addr, "POST", "/reload", &[auth], &[]).await;
    assert_eq!(syn_st, 422);
    assert_eq!(
        serde_json::from_slice::<Value>(&syn_body).unwrap()["ok"],
        false
    );

    std::fs::write(
        &star_file,
        r#"
S = state_space("parked")
chart = statechart(
    id = "pipeline",
    initial = "not_a_state_symbol",
    states = {S.parked: state()},
)
"#,
    )
    .unwrap();
    let (ty_st, _, ty_body) = http_request_close(addr, "POST", "/reload", &[auth], &[]).await;
    assert_eq!(ty_st, 422);
    assert_eq!(
        serde_json::from_slice::<Value>(&ty_body).unwrap()["ok"],
        false
    );

    let (m_still_st, _, m_still_body) =
        http_request_close(addr, "GET", "/machines/pipeline", &[auth], &[]).await;
    assert_eq!(m_still_st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&m_still_body).unwrap()["default_context"]["rev"],
        1
    );

    let v2_star = r#"
S = state_space("triage_v2", "done")
chart = statechart(
    id = "pipeline",
    initial = S.triage_v2,
    context = {"rev": 2},
    states = {
        S.triage_v2: state(on = [transition(event = "SHIP", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
    let v2_ui = r#"{
  "machine": "pipeline",
  "views": {
    "triage_v2": {
      "root": "card",
      "elements": {
        "card": { "type": "Card", "props": { "title": "Pipeline v2" } }
      }
    }
  }
}"#;
    std::fs::write(&star_file, v2_star).unwrap();
    std::fs::write(&ui_file, v2_ui).unwrap();
    std::fs::write(
        workflows_dir.join("added.star"),
        r#"
S = state_space("ready")
chart = statechart(id = "added_machine", initial = S.ready, states = {S.ready: state()})
"#,
    )
    .unwrap();

    let (rel_st, _, rel_body) = http_request_close(addr, "POST", "/reload", &[auth], &[]).await;
    assert_eq!(rel_st, 200);
    let rel_json: Value = serde_json::from_slice(&rel_body).unwrap();
    assert_eq!(rel_json["ok"], true);
    let machines = rel_json["machines"].as_array().unwrap();
    assert!(machines.contains(&json!("pipeline")));
    assert!(machines.contains(&json!("added_machine")));

    let (new_st, _, new_body) = http_request_close(
        addr,
        "POST",
        "/machines/pipeline/instances",
        &[auth, ("Content-Type", "application/json")],
        br#"{"id":"v2-inst"}"#,
    )
    .await;
    assert_eq!(new_st, 201);
    let new_snap: Value = serde_json::from_slice(&new_body).unwrap();
    assert_eq!(new_snap["active_states"], json!(["triage_v2"]));
    assert_eq!(new_snap["context"]["rev"], 2);

    step_release.notify_waiters();
    let mut active_completed = false;
    for _ in 0..40 {
        let (_, _, b) = http_request_close(
            addr,
            "GET",
            "/machines/pipeline/instances/active-1",
            &[auth],
            &[],
        )
        .await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        if v["status"] == "completed" {
            active_completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(active_completed, "live running actor must complete cleanly across reload");

    let (parked_ev_st, _, parked_ev_body) = http_request_close(
        addr,
        "POST",
        "/machines/pipeline/instances/parked-1/events/APPROVE",
        &[auth],
        &[],
    )
    .await;
    assert_eq!(parked_ev_st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&parked_ev_body).unwrap()["status"],
        "completed"
    );

    let (dl_st, _, dl_bytes) = http_request_close(
        addr,
        "GET",
        &format!(
            "/machines/pipeline/instances/parked-1/files/{}",
            blob_ref.blob_id
        ),
        &[auth],
        &[],
    )
    .await;
    assert_eq!(dl_st, 200);
    assert_eq!(dl_bytes, b"blob-survives-reload");

    shutdown.notify_waiters();
    server_task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn command_keep_awake_env_acquires_renews_and_releases_on_completion_failure_and_cancel() {
    use std::os::unix::fs::PermissionsExt;

    if std::env::var("STARNESS_SUBPROC_KEEP_AWAKE").as_deref() == Ok("1") {
        run_command_keep_awake_subprocess_assertions().await;
        return;
    }

    let dir = TempTestDir::new("keep-awake-env");
    let log_path = dir.path().join("keepawake.log");
    let script_path = dir.path().join("keep-awake-fake.sh");
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nexit 0\n",
            log_path.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();

    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("command_keep_awake_env_acquires_renews_and_releases_on_completion_failure_and_cancel")
        .arg("--nocapture")
        .env("STARNESS_SUBPROC_KEEP_AWAKE", "1")
        .env("STARNESS_KEEP_AWAKE_CMD", &script_path)
        .env("STARNESS_KEEP_AWAKE_ACQUIRE_ARGS", "hold --ttl 5m")
        .env("STARNESS_KEEP_AWAKE_RELEASE_ARGS", "drop --now")
        .env("STARNESS_SUBPROC_KEEP_AWAKE_LOG", &log_path)
        .output()
        .await
        .expect("spawn isolated env test subprocess");
    assert!(
        output.status.success(),
        "subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
async fn run_command_keep_awake_subprocess_assertions() {
    let log_path = PathBuf::from(std::env::var("STARNESS_SUBPROC_KEEP_AWAKE_LOG").unwrap());

    let chart = compile_inline(
        "ka_jobs.star",
        r#"
Ctx = record(mode = field(str, "ok"))
S = state_space("working", "done", "failed")
chart = statechart(
    id = "ka_jobs",
    initial = S.working,
    context = Ctx(),
    states = {
        S.working: state(
            invoke = invoke(
                src = "controlled_job",
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#,
    );

    let job_started = Arc::new(Notify::new());
    let release_ok = Arc::new(Notify::new());
    let release_err = Arc::new(Notify::new());
    let st_c = Arc::clone(&job_started);
    let ok_c = Arc::clone(&release_ok);
    let err_c = Arc::clone(&release_err);

    let callbacks =
        HostCallbacks::new().on_async_service("controlled_job", move |_exec, ctx, _input| {
            let st = Arc::clone(&st_c);
            let ok_n = Arc::clone(&ok_c);
            let err_n = Arc::clone(&err_c);
            let mode = ctx["mode"].as_str().unwrap_or("ok").to_owned();
            Box::pin(async move {
                st.notify_waiters();
                match mode.as_str() {
                    "fail" => {
                        err_n.notified().await;
                        anyhow::bail!("synthetic invoke failure")
                    }
                    _ => {
                        ok_n.notified().await;
                        Ok(json!({"ok": true}))
                    }
                }
            })
        });

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart,
            callbacks,
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            keep_awake_renew_interval: Some(Duration::from_millis(50)),
            ..ServeOptions::default()
        },
    ));

    let read_lines = |p: &Path| -> Vec<String> {
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect()
    };

    let wait_for_releases = |count: usize| {
        let lp = log_path.clone();
        async move {
            for _ in 0..60 {
                let c = read_lines(&lp)
                    .iter()
                    .filter(|l| l.as_str() == "drop --now")
                    .count();
                if c >= count {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            false
        }
    };

    let w1 = job_started.notified();
    let (st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/ka_jobs/instances",
        &[("Content-Type", "application/json")],
        br#"{"id":"run-ok","context":{"mode":"ok"}}"#,
    )
    .await;
    assert_eq!(st, 201);
    tokio::time::timeout(Duration::from_secs(2), w1)
        .await
        .unwrap();
    for _ in 0..100 {
        if read_lines(&log_path)
            .iter()
            .filter(|l| l.as_str() == "hold --ttl 5m")
            .count()
            >= 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    release_ok.notify_waiters();
    assert!(wait_for_releases(1).await, "expected release #1 after completion");
    let phase1 = read_lines(&log_path);
    assert!(
        phase1
            .iter()
            .filter(|l| l.as_str() == "hold --ttl 5m")
            .count()
            >= 2,
        "expected acquire + renewal in phase 1, got: {phase1:?}"
    );
    assert_eq!(phase1.last().map(String::as_str), Some("drop --now"));

    let w2 = job_started.notified();
    let (st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/ka_jobs/instances",
        &[("Content-Type", "application/json")],
        br#"{"id":"run-fail","context":{"mode":"fail"}}"#,
    )
    .await;
    assert_eq!(st, 201);
    tokio::time::timeout(Duration::from_secs(2), w2)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    release_err.notify_waiters();
    assert!(wait_for_releases(2).await, "expected release #2 after invoke failure");
    assert_eq!(
        read_lines(&log_path).last().map(String::as_str),
        Some("drop --now")
    );

    let w3 = job_started.notified();
    let (st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/ka_jobs/instances",
        &[("Content-Type", "application/json")],
        br#"{"id":"run-cancel","context":{"mode":"ok"}}"#,
    )
    .await;
    assert_eq!(st, 201);
    tokio::time::timeout(Duration::from_secs(2), w3)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let (del_st, _, _) =
        http_request_close(addr, "DELETE", "/machines/ka_jobs/instances/run-cancel", &[], &[])
            .await;
    assert_eq!(del_st, 200);
    assert!(wait_for_releases(3).await, "expected release #3 after invoke cancel");
    assert_eq!(
        read_lines(&log_path).last().map(String::as_str),
        Some("drop --now")
    );

    shutdown.notify_waiters();
    server_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn custom_serve_auth_header_authenticates_without_authorization_and_rejects_pre_body() {
    if std::env::var("STARNESS_SUBPROC_CUSTOM_AUTH").as_deref() == Ok("1") {
        run_custom_serve_auth_header_assertions().await;
        return;
    }

    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("custom_serve_auth_header_authenticates_without_authorization_and_rejects_pre_body")
        .arg("--nocapture")
        .env("STARNESS_SUBPROC_CUSTOM_AUTH", "1")
        .env("STARNESS_SERVE_AUTH_HEADER", "x-starness-serve-token")
        .output()
        .await
        .expect("spawn isolated custom auth header subprocess");
    assert!(
        output.status.success(),
        "custom auth header subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn run_custom_serve_auth_header_assertions() {
    let chart = compile_inline(
        "custom_auth.star",
        r#"
S = state_space("idle")
chart = statechart(id = "custom_auth", initial = S.idle, states = {S.idle: state()})
"#,
    );

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let auth = BearerTokenAuthenticator::from_str_secret("tok-custom-hdr").with_env_header();
    assert_eq!(auth.header_name(), "x-starness-serve-token");

    let server_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart,
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            authenticator: Some(Arc::new(auth)),
            ..ServeOptions::default()
        },
    ));

    // Unauthenticated /health stays minimal even when an unrelated proxy Authorization header is present.
    let (h_unauth_st, _, h_unauth_body) = http_request_close(
        addr,
        "GET",
        "/health",
        &[("Authorization", "Bearer upstream-proxy-token")],
        &[],
    )
    .await;
    assert_eq!(h_unauth_st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&h_unauth_body).unwrap(),
        json!({"ok": true})
    );

    // Custom header (raw token, no Authorization header) unlocks full /health telemetry.
    let (h_auth_st, _, h_auth_body) = http_request_close(
        addr,
        "GET",
        "/health",
        &[("X-Starness-Serve-Token", "tok-custom-hdr")],
        &[],
    )
    .await;
    assert_eq!(h_auth_st, 200);
    let h_auth_json: Value = serde_json::from_slice(&h_auth_body).unwrap();
    assert_eq!(h_auth_json["ok"], true);
    assert!(h_auth_json.get("in_flight_invokes").is_some());

    // Protected route succeeds with raw token even when Authorization holds a different proxy token.
    let (c1_st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/custom_auth/instances",
        &[
            ("Authorization", "Bearer proxy-edge-token"),
            ("X-Starness-Serve-Token", "tok-custom-hdr"),
            ("Content-Type", "application/json"),
        ],
        br#"{"id":"hdr-raw"}"#,
    )
    .await;
    assert_eq!(c1_st, 201);

    // Protected route also succeeds with `Bearer <token>` in the custom header and no Authorization.
    let (c2_st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/custom_auth/instances",
        &[
            ("X-Starness-Serve-Token", "Bearer tok-custom-hdr"),
            ("Content-Type", "application/json"),
        ],
        br#"{"id":"hdr-bearer"}"#,
    )
    .await;
    assert_eq!(c2_st, 201);

    // Missing custom header rejects with 401 before reading a chunked body.
    let mut s_missing = TcpStream::connect(addr).await.unwrap();
    s_missing
        .write_all(
            b"POST /machines/custom_auth/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-custom-hdr\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
    let mut buf_missing = vec![0_u8; 2048];
    let n_missing = tokio::time::timeout(Duration::from_millis(500), s_missing.read(&mut buf_missing))
        .await
        .expect("401 returned before reading chunked body when custom header is missing")
        .unwrap();
    let (st_missing, _, _) = parse_raw_http_response(&buf_missing[..n_missing]);
    assert_eq!(st_missing, 401);
    drop(s_missing);

    // Wrong custom header rejects with 401 before reading a chunked body.
    let mut s_wrong = TcpStream::connect(addr).await.unwrap();
    s_wrong
        .write_all(
            b"POST /machines/custom_auth/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Starness-Serve-Token: wrong-token\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
    let mut buf_wrong = vec![0_u8; 2048];
    let n_wrong = tokio::time::timeout(Duration::from_millis(500), s_wrong.read(&mut buf_wrong))
        .await
        .expect("401 returned before reading chunked body when custom header is wrong")
        .unwrap();
    let (st_wrong, _, _) = parse_raw_http_response(&buf_wrong[..n_wrong]);
    assert_eq!(st_wrong, 401);
    drop(s_wrong);

    shutdown.notify_waiters();
    server_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn ai_gateway_routes_fireworks_llm_with_attribution_headers_and_redacts_traces() {
    if std::env::var("STARNESS_SUBPROC_GATEWAY").as_deref() == Ok("1") {
        run_ai_gateway_subprocess_assertions().await;
        return;
    }

    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("ai_gateway_routes_fireworks_llm_with_attribution_headers_and_redacts_traces")
        .arg("--nocapture")
        .env("STARNESS_SUBPROC_GATEWAY", "1")
        .output()
        .await
        .expect("spawn isolated gateway test subprocess");
    assert!(
        output.status.success(),
        "gateway subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn run_ai_gateway_subprocess_assertions() {
    let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let captured_req = Arc::new(tokio::sync::Mutex::new(None::<(String, Value)>));
    let cap_clone = Arc::clone(&captured_req);

    let gw_task = tokio::spawn(async move {
        let (mut socket, _) = gw_listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 4096];
        loop {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(sep) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head_str = std::str::from_utf8(&buf[..sep]).unwrap();
                let content_len = head_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                if buf.len() >= sep + 4 + content_len {
                    let head_owned = head_str.to_owned();
                    let body_json: Value =
                        serde_json::from_slice(&buf[sep + 4..sep + 4 + content_len]).unwrap();
                    *cap_clone.lock().await = Some((head_owned, body_json));
                    break;
                }
            }
        }
        let reply = json!({
            "id": "chatcmpl-gw-1",
            "object": "chat.completion",
            "created": 1_700_000_000,
            "model": "accounts/fireworks/models/deepseek-v4p1-flash-1214",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "gateway-verified" },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 3,
                "total_tokens": 13
            }
        });
        let reply_bytes = serde_json::to_vec(&reply).unwrap();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply_bytes.len()
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.write_all(&reply_bytes).await.unwrap();
    });

    let gateway_secret = "st_sp_test_secret_gateway_token_42";
    unsafe {
        std::env::set_var("STARNESS_AI_GATEWAY_URL", format!("http://{gw_addr}"));
        std::env::set_var("STARNESS_AI_GATEWAY_TOKEN", gateway_secret);
    }

    let chart = compile_inline(
        "gw_agent.star",
        r#"
load("@starness/llm", "invoke_llm", "llm_text")
Ctx = record(answer = field(str, ""))
S = state_space("asking", "done", "failed")
chart = statechart(
    id = "gw_agent",
    initial = S.asking,
    context = Ctx(),
    states = {
        S.asking: state(
            invoke = invoke_llm(
                model = "fireworks-ai/deepseek-v4p1-flash-1214",
                prompt = "ping",
                stream = False,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, answer = llm_text(ev)),
                ),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#,
    );

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart,
            callbacks: HostCallbacks::with_builtins(),
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            ..ServeOptions::default()
        },
    ));

    let (st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/gw_agent/instances",
        &[("Content-Type", "application/json")],
        br#"{"id":"gw-run-1"}"#,
    )
    .await;
    assert_eq!(st, 201);

    gw_task.await.unwrap();

    let mut completed = None;
    for _ in 0..50 {
        let (_, _, b) =
            http_request_close(addr, "GET", "/machines/gw_agent/instances/gw-run-1", &[], &[])
                .await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        if v["status"] == "completed" {
            completed = Some(v);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let snap = completed.expect("gw-run-1 should complete");
    assert_eq!(snap["context"]["answer"], "gateway-verified");

    let (raw_head, req_json) = captured_req
        .lock()
        .await
        .clone()
        .expect("gateway captured request");
    let head_lower = raw_head.to_ascii_lowercase();
    assert!(
        raw_head.starts_with("POST /llm/fireworks-ai/chat/completions "),
        "unexpected gateway path: {raw_head}"
    );
    assert!(head_lower.contains(&format!("authorization: bearer {gateway_secret}")));
    assert!(head_lower.contains("x-starness-machine: gw_agent"));
    assert!(head_lower.contains("x-starness-run-id: gw-run-1"));
    assert!(head_lower.contains("x-starness-state: asking"));
    assert!(
        req_json.get("max_tokens").is_none(),
        "Fireworks gateway request must not inject 512000 default max_tokens: {req_json}"
    );

    let (tr_st, _, tr_bytes) = http_request_close(
        addr,
        "GET",
        "/machines/gw_agent/instances/gw-run-1/trace?format=jsonl",
        &[],
        &[],
    )
    .await;
    assert_eq!(tr_st, 200);
    let tr_text = String::from_utf8(tr_bytes).unwrap();
    assert!(
        !tr_text.contains(gateway_secret),
        "gateway token leaked into trace output"
    );

    shutdown.notify_waiters();
    server_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn shutdown_terminates_promptly_with_keep_alive_and_open_sse_trace_clients() {
    let chart = compile_inline(
        "long_lived.star",
        r#"
S = state_space("idle")
chart = statechart(
    id = "long_lived",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "PING", target = S.idle)]),
    },
)
"#,
    );

    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart,
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            shutdown: Some(Arc::clone(&shutdown)),
            ..ServeOptions::default()
        },
    ));

    let (c_st, _, _) = http_request_close(
        addr,
        "POST",
        "/machines/long_lived/instances",
        &[("Content-Type", "application/json")],
        br#"{"id":"stay-open"}"#,
    )
    .await;
    assert_eq!(c_st, 201);

    let mut keep_alive_conn = TcpStream::connect(addr).await.unwrap();
    for _ in 0..2 {
        keep_alive_conn
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut buf = vec![0_u8; 4096];
        let n = keep_alive_conn.read(&mut buf).await.unwrap();
        let (st, _, _) = parse_raw_http_response(&buf[..n]);
        assert_eq!(st, 200);
    }

    let mut global_sse = BufReader::new(TcpStream::connect(addr).await.unwrap());
    global_sse
        .get_mut()
        .write_all(b"GET /trace HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\n\r\n")
        .await
        .unwrap();
    let mut first_line = String::new();
    global_sse.read_line(&mut first_line).await.unwrap();
    assert!(first_line.starts_with("HTTP/1.1 200 "));

    let mut inst_sse = BufReader::new(TcpStream::connect(addr).await.unwrap());
    inst_sse
        .get_mut()
        .write_all(
            b"GET /machines/long_lived/instances/stay-open/trace HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\n\r\n",
        )
        .await
        .unwrap();
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(2), inst_sse.read_line(&mut line))
            .await
            .expect("initial SSE event")
            .unwrap();
        assert!(n > 0);
        if line.starts_with("data: ") && line.contains(r#""kind":"started""#) {
            break;
        }
    }

    let shutdown_start = Instant::now();
    shutdown.notify_waiters();
    tokio::time::timeout(Duration::from_millis(500), server_task)
        .await
        .expect("server must shut down within 500ms while keep-alive and SSE clients are open")
        .unwrap()
        .unwrap();
    assert!(shutdown_start.elapsed() < Duration::from_millis(500));

    let mut ka_eof = Vec::new();
    let ka_n = tokio::time::timeout(
        Duration::from_millis(500),
        keep_alive_conn.read_to_end(&mut ka_eof),
    )
    .await
    .expect("keep-alive socket closed at EOF")
    .unwrap();
    assert_eq!(ka_n, 0);

    let mut global_tail = Vec::new();
    tokio::time::timeout(
        Duration::from_millis(500),
        global_sse.read_to_end(&mut global_tail),
    )
    .await
    .expect("global SSE socket closed at EOF")
    .unwrap();

    let mut inst_tail = Vec::new();
    tokio::time::timeout(
        Duration::from_millis(500),
        inst_sse.read_to_end(&mut inst_tail),
    )
    .await
    .expect("instance SSE socket closed at EOF")
    .unwrap();
}
