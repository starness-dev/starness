use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::handshake::server::{Request as WsRequest, Response as WsResponse};

fn starness_bin() -> &'static str {
    env!("CARGO_BIN_EXE_starness")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "starness-cloud-cli-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    auth: Option<String>,
    body: String,
}

struct MockControlPlane {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    abort_handle: tokio::task::AbortHandle,
}

impl Drop for MockControlPlane {
    fn drop(&mut self) {
        self.abort_handle.abort();
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut content_len: usize = 0;
    let mut auth = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            } else if key == "authorization" {
                auth = Some(val.to_owned());
            }
        }
    }
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).to_string();
    Some(RecordedRequest {
        method,
        target,
        auth,
        body,
    })
}

async fn write_json_response(stream: &mut tokio::net::TcpStream, status: &str, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap();
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&bytes).await;
    let _ = stream.flush().await;
}

async fn start_mock_control_plane() -> MockControlPlane {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let reqs_clone = Arc::clone(&requests);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let reqs_inner = Arc::clone(&reqs_clone);
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                reqs_inner.lock().unwrap().push(req.clone());

                if req.auth.as_deref() != Some("Bearer st_pat_mock_token_1234567890abcdef") {
                    write_json_response(
                        &mut stream,
                        "401 Unauthorized",
                        &json!({
                            "error": "auth_required",
                            "message": "invalid or missing bearer token"
                        }),
                    )
                    .await;
                    return;
                }

                let (path, query) = req
                    .target
                    .split_once('?')
                    .unwrap_or((req.target.as_str(), ""));

                match (req.method.as_str(), path) {
                    ("GET", "/v1/status") => {
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "schema_version": 1,
                                "ok": true,
                                "org": {
                                    "org_id": "org_mock_1",
                                    "slug": "acme",
                                    "plan_tier": "pro"
                                },
                                "wallet": {
                                    "credits_posted_ns": 1_000_000_000_i64,
                                    "debits_posted_ns": 50_000_000_i64,
                                    "debits_pending_ns": 0_i64,
                                    "available_ns": 950_000_000_i64,
                                    "available_usd": 0.95,
                                    "held_usd": 0.0
                                },
                                "workspaces": [{
                                    "workspace_id": "ws_mock_default",
                                    "org_id": "org_mock_1",
                                    "org_slug": "acme",
                                    "slug": "default",
                                    "disk_mode": "durable",
                                    "status": "ready",
                                    "active_lease_hours": 0.1,
                                    "disk_used_bytes": 1024,
                                    "urls": {
                                        "workspace_subdomain": "https://default--acme.starness.run"
                                    }
                                }]
                            }),
                        )
                        .await;
                    }
                    ("GET", "/v1/workspaces") => {
                        let list = if query == "slug=staging" {
                            json!([])
                        } else {
                            json!([{
                                "workspace_id": "ws_mock_default",
                                "org_id": "org_mock_1",
                                "org_slug": "acme",
                                "slug": "default",
                                "disk_mode": "durable",
                                "status": "ready",
                                "active_lease_hours": 0.1,
                                "disk_used_bytes": 1024,
                                "urls": {
                                    "workspace_subdomain": "https://default--acme.starness.run"
                                }
                            }])
                        };
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "schema_version": 1,
                                "ok": true,
                                "workspaces": list
                            }),
                        )
                        .await;
                    }
                    ("POST", "/v1/workspaces") => {
                        let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                        let slug = body["slug"].as_str().unwrap_or("staging");
                        write_json_response(
                            &mut stream,
                            "201 Created",
                            &json!({
                                "workspace_id": format!("ws_created_{slug}"),
                                "org_id": "org_mock_1",
                                "org_slug": "acme",
                                "slug": slug,
                                "disk_mode": "durable",
                                "status": "ready",
                                "active_lease_hours": 0.0,
                                "disk_used_bytes": 0,
                                "urls": {
                                    "workspace_subdomain": format!("https://{slug}--acme.starness.run")
                                }
                            }),
                        )
                        .await;
                    }
                    ("POST", p) if p.starts_with("/v1/workspaces/") && p.ends_with("/deployments") => {
                        let ws_id = p
                            .trim_start_matches("/v1/workspaces/")
                            .trim_end_matches("/deployments");
                        write_json_response(
                            &mut stream,
                            "201 Created",
                            &json!({
                                "schema_version": 1,
                                "ok": true,
                                "deployment_id": "dep_mock_1",
                                "workspace_id": ws_id,
                                "version": 1,
                                "machines": ["hello_cloud"],
                                "reloaded_in_place": true,
                                "capabilities": {},
                                "urls": {
                                    "workflow_subdomains": {
                                        "hello_cloud": "https://hello_cloud--default--acme.starness.run"
                                    },
                                    "api": format!("https://api.starness.cloud/v1/workspaces/{ws_id}"),
                                    "mcp": format!("https://api.starness.cloud/v1/workspaces/{ws_id}/mcp")
                                }
                            }),
                        )
                        .await;
                    }
                    ("POST", "/v1/workspaces/ws_mock_default/machines/hello_cloud/instances") => {
                        let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                        let inst_id = body
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("inst_mock_42");
                        write_json_response(
                            &mut stream,
                            "201 Created",
                            &json!({
                                "id": inst_id,
                                "machine": "hello_cloud",
                                "status": "completed",
                                "done": true,
                                "active_states": ["completed"],
                                "context": {
                                    "reply": "hello from mock cloud"
                                },
                                "usage": {
                                    "total_tokens": 42,
                                    "total_cost_usd": 0.00012
                                }
                            }),
                        )
                        .await;
                    }
                    ("GET", "/v1/workspaces/ws_mock_default/machines/hello_cloud/instances/inst_mock_42/trace") => {
                        if query.contains("follow=true") {
                            let sse = concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/event-stream; charset=utf-8\r\n",
                                "Cache-Control: no-cache\r\n",
                                "Connection: close\r\n\r\n",
                                "id: 1\n",
                                "data: {\"seq\":1,\"event\":\"started\",\"machine\":\"hello_cloud\"}\n\n",
                                "id: 2\n",
                                "data: {\"seq\":2,\"event\":\"stopped\",\"status\":\"completed\"}\n\n"
                            );
                            let _ = stream.write_all(sse.as_bytes()).await;
                            let _ = stream.flush().await;
                        } else {
                            let jsonl = concat!(
                                "{\"seq\":1,\"event\":\"started\"}\n",
                                "{\"seq\":2,\"event\":\"transition\",\"to\":\"asking\"}\n",
                                "{\"seq\":3,\"event\":\"stopped\",\"status\":\"completed\"}\n"
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                jsonl.len(),
                                jsonl
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            let _ = stream.flush().await;
                        }
                    }
                    _ => {
                        write_json_response(
                            &mut stream,
                            "404 Not Found",
                            &json!({
                                "error": "not_found",
                                "message": format!("unhandled mock route {} {}", req.method, req.target)
                            }),
                        )
                        .await;
                    }
                }
            });
        }
    });

    MockControlPlane {
        base_url: format!("http://{addr}"),
        requests,
        abort_handle: handle.abort_handle(),
    }
}

#[test]
fn non_tty_unauthenticated_commands_fail_immediately_with_auth_required_json() {
    let dir = temp_dir("unauth");
    let entry = dir.join("hello.star");
    fs::write(&entry, "x = 1\n").unwrap();

    let cases: Vec<Vec<String>> = vec![
        vec!["cloud".into(), "status".into(), "--json".into()],
        vec![
            "cloud".into(),
            "deploy".into(),
            entry.display().to_string(),
            "--json".into(),
        ],
        vec![
            "deploy".into(),
            entry.display().to_string(),
            "--json".into(),
        ],
        vec![
            "cloud".into(),
            "run".into(),
            "hello".into(),
            "--json".into(),
        ],
        vec![
            "cloud".into(),
            "logs".into(),
            "hello".into(),
            "inst_1".into(),
            "--json".into(),
        ],
        vec![
            "cloud".into(),
            "send".into(),
            "hello".into(),
            "inst_1".into(),
            "APPROVE".into(),
            "--json".into(),
        ],
        vec![
            "cloud".into(),
            "secrets".into(),
            "list".into(),
            "--json".into(),
        ],
        vec![
            "cloud".into(),
            "triggers".into(),
            "list".into(),
            "--json".into(),
        ],
        vec![
            "cloud".into(),
            "domains".into(),
            "list".into(),
            "--json".into(),
        ],
        vec![
            "cloud".into(),
            "exec".into(),
            "--json".into(),
            "--".into(),
            "id".into(),
        ],
    ];

    let mock_keychain = dir.join("empty_keychain.json");

    for args in cases {
        let out = Command::new(starness_bin())
            .args(&args)
            .env_remove("STARNESS_CLOUD_TOKEN")
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_keychain)
            .stdin(Stdio::null())
            .output()
            .expect("spawn starness");
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit code 1 for {args:?}, got {:?}",
            out.status.code()
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!("expected valid JSON on stdout for {args:?}: {e}; stdout={stdout:?}")
        });
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error"], "auth_required");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn deploy_rejects_path_traversal_and_absolute_loads_before_network() {
    let outer = temp_dir("traversal-cli");
    let inner = outer.join("app");
    fs::create_dir_all(&inner).unwrap();
    fs::write(outer.join("outside.star"), "OUT = 1\n").unwrap();
    let bad_rel = inner.join("bad_rel.star");
    fs::write(&bad_rel, "load(\"../outside.star\", \"OUT\")\nx = OUT\n").unwrap();
    let bad_abs = inner.join("bad_abs.star");
    fs::write(&bad_abs, "load(\"/etc/passwd\", \"X\")\nx = X\n").unwrap();

    for (path, expected_err) in [(&bad_rel, "path_traversal"), (&bad_abs, "invalid_load_path")] {
        let out = Command::new(starness_bin())
            .args(["cloud", "deploy", &path.display().to_string(), "--json"])
            .env("STARNESS_CLOUD_TOKEN", "st_pat_mock_token_1234567890abcdef")
            .env("STARNESS_CLOUD_URL", "http://127.0.0.1:1")
            .stdin(Stdio::null())
            .output()
            .expect("spawn starness");
        assert_eq!(out.status.code(), Some(1));
        let parsed: Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error"], expected_err);
    }

    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn run_rejects_mutually_exclusive_input_and_context() {
    let out = Command::new(starness_bin())
        .args([
            "cloud",
            "run",
            "hello",
            "--input",
            "{}",
            "--context",
            "{}",
            "--json",
        ])
        .env("STARNESS_CLOUD_TOKEN", "st_pat_mock_token_1234567890abcdef")
        .env("STARNESS_CLOUD_URL", "http://127.0.0.1:1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn starness");
    assert_eq!(out.status.code(), Some(1));
    let parsed: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"], "conflicting_arguments");
}

#[tokio::test]
async fn end_to_end_cli_against_mock_control_plane_http_and_sse() {
    let server = start_mock_control_plane().await;
    let token = "st_pat_mock_token_1234567890abcdef";

    let dir = temp_dir("mock-e2e");
    fs::create_dir_all(dir.join("helpers")).unwrap();
    let entry = dir.join("hello.star");
    fs::write(
        &entry,
        r#"load("@starness/llm", "invoke_llm")
load("helpers/prompt.star", "PROMPT")
P = PROMPT
"#,
    )
    .unwrap();
    fs::write(dir.join("hello.ui.json"), r#"{"version":1,"views":[]}"#).unwrap();
    fs::write(dir.join("helpers/prompt.star"), "PROMPT = \"hi\"\n").unwrap();

    // 1. status --json
    let base_url = server.base_url.clone();
    let status_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args(["cloud", "status", "--json"])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(status_out.status.success());
    let status_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&status_out.stdout).trim()).unwrap();
    assert_eq!(status_json["schema_version"], 1);
    assert_eq!(status_json["ok"], true);
    assert_eq!(status_json["org"]["slug"], "acme");

    // 2. cloud deploy --create-workspace staging --json (multi-file + .ui.json)
    let base_url = server.base_url.clone();
    let entry_str = entry.display().to_string();
    let deploy_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "deploy",
                &entry_str,
                "--create-workspace",
                "staging",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        deploy_out.status.success(),
        "deploy failed: {}",
        String::from_utf8_lossy(&deploy_out.stderr)
    );
    let deploy_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&deploy_out.stdout).trim()).unwrap();
    assert_eq!(deploy_json["schema_version"], 1);
    assert_eq!(deploy_json["ok"], true);
    assert_eq!(deploy_json["workspace_id"], "ws_created_staging");
    assert_eq!(deploy_json["reloaded_in_place"], true);

    // 3. top-level alias `starness deploy`
    let base_url = server.base_url.clone();
    let entry_str = entry.display().to_string();
    let alias_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "deploy",
                &entry_str,
                "--workspace",
                "ws_mock_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(alias_out.status.success());
    let alias_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&alias_out.stdout).trim()).unwrap();
    assert_eq!(alias_json["schema_version"], 1);
    assert_eq!(alias_json["ok"], true);
    assert_eq!(alias_json["workspace_id"], "ws_mock_default");

    // 4. cloud run --input '{}' --wait --id inst_mock_42 --idempotent --json
    let base_url = server.base_url.clone();
    let run_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "run",
                "hello_cloud",
                "--workspace",
                "default",
                "--input",
                r#"{"prompt":"hi"}"#,
                "--id",
                "inst_mock_42",
                "--idempotent",
                "--wait",
                "--timeout-ms",
                "15000",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        run_out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&run_out.stdout).trim()).unwrap();
    assert_eq!(run_json["schema_version"], 1);
    assert_eq!(run_json["ok"], true);
    assert_eq!(run_json["id"], "inst_mock_42");
    assert_eq!(run_json["status"], "completed");
    assert_eq!(run_json["usage"]["total_tokens"], 42);

    // 5. cloud logs --after 0 --limit 2 --json (paged JSONL)
    let base_url = server.base_url.clone();
    let logs_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "logs",
                "hello_cloud",
                "inst_mock_42",
                "--workspace",
                "ws_mock_default",
                "--after",
                "0",
                "--limit",
                "2",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(logs_out.status.success());
    let logs_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&logs_out.stdout).trim()).unwrap();
    assert_eq!(logs_json["schema_version"], 1);
    assert_eq!(logs_json["ok"], true);
    assert_eq!(logs_json["count"], 2);
    assert_eq!(logs_json["truncated"], true);
    assert_eq!(logs_json["next_after"], 2);
    assert_eq!(logs_json["records"].as_array().unwrap().len(), 2);

    // 6. cloud logs -f --json (SSE streaming)
    let base_url = server.base_url.clone();
    let sse_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "logs",
                "hello_cloud",
                "inst_mock_42",
                "--workspace",
                "ws_mock_default",
                "--after",
                "0",
                "-f",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(sse_out.status.success());
    let sse_stdout = String::from_utf8_lossy(&sse_out.stdout);
    let sse_lines: Vec<Value> = sse_stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid NDJSON SSE line"))
        .collect();
    assert_eq!(sse_lines.len(), 2);
    assert_eq!(sse_lines[0]["schema_version"], 1);
    assert_eq!(sse_lines[0]["ok"], true);
    assert_eq!(sse_lines[0]["record"]["seq"], 1);
    assert_eq!(sse_lines[1]["record"]["seq"], 2);

    // Verify bundled files transmitted in deploy request body
    let recorded = server.requests.lock().unwrap();
    let deploy_req = recorded
        .iter()
        .find(|r| r.method == "POST" && r.target == "/v1/workspaces/ws_created_staging/deployments")
        .expect("recorded deploy request");
    let deploy_body: Value = serde_json::from_str(&deploy_req.body).unwrap();
    assert_eq!(deploy_body["entry_file"], "hello.star");
    let files_obj = deploy_body["files"].as_object().unwrap();
    assert!(files_obj.contains_key("hello.star"));
    assert!(files_obj.contains_key("hello.ui.json"));
    assert!(files_obj.contains_key("helpers/prompt.star"));
    assert_eq!(files_obj.len(), 3);

    // Verify run request query and body
    let run_req = recorded
        .iter()
        .find(|r| {
            r.method == "POST"
                && r.target
                    .starts_with("/v1/workspaces/ws_mock_default/machines/hello_cloud/instances")
        })
        .expect("recorded run request");
    assert!(run_req.target.contains("wait=true"));
    assert!(run_req.target.contains("timeout_ms=15000"));
    let run_body: Value = serde_json::from_str(&run_req.body).unwrap();
    assert_eq!(run_body["id"], "inst_mock_42");
    assert_eq!(run_body["idempotent"], true);
    assert_eq!(run_body["input"]["prompt"], "hi");

    let _ = fs::remove_dir_all(&dir);
}

#[derive(Default)]
struct StatefulStubData {
    device_polls: u32,
    expire_device: bool,
    issued_token: String,
    required_deploy_secrets: Vec<String>,
    secrets: BTreeMap<String, (String, String)>,
    triggers: BTreeMap<String, Value>,
    domains: BTreeMap<String, Value>,
    sent_events: Vec<(String, String, Value)>,
}

struct StatefulStubServer {
    base_url: String,
    state: Arc<Mutex<StatefulStubData>>,
    abort_handle: tokio::task::AbortHandle,
}

impl Drop for StatefulStubServer {
    fn drop(&mut self) {
        self.abort_handle.abort();
    }
}

async fn start_stateful_stub(initial: StatefulStubData) -> StatefulStubServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(initial));
    let state_clone = Arc::clone(&state);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let st = Arc::clone(&state_clone);
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                let (path, _query) = req
                    .target
                    .split_once('?')
                    .unwrap_or((req.target.as_str(), ""));

                // Unauthenticated RFC 8628 device authorization endpoints
                if req.method == "POST" && path == "/v1/auth/device" {
                    write_json_response(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "device_code": "dev_code_stub_1",
                            "user_code": "ABCD-EFGH",
                            "verification_uri": "https://app.starness.cloud/device",
                            "verification_uri_complete": "https://app.starness.cloud/device?user_code=ABCD-EFGH",
                            "expires_in": 60,
                            "interval_ms": 10
                        }),
                    )
                    .await;
                    return;
                }
                if req.method == "POST" && path == "/v1/auth/device/token" {
                    let (status, body) = {
                        let mut guard = st.lock().unwrap();
                        guard.device_polls += 1;
                        if guard.expire_device {
                            (
                                "400 Bad Request",
                                json!({
                                    "error": "expired_token",
                                    "message": "device code expired"
                                }),
                            )
                        } else if guard.device_polls == 1 {
                            (
                                "400 Bad Request",
                                json!({
                                    "error": "authorization_pending",
                                    "message": "waiting for user approval"
                                }),
                            )
                        } else if guard.device_polls == 2 {
                            (
                                "400 Bad Request",
                                json!({
                                    "error": "slow_down",
                                    "message": "polling too quickly"
                                }),
                            )
                        } else {
                            (
                                "200 OK",
                                json!({
                                    "access_token": guard.issued_token,
                                    "token_type": "Bearer",
                                    "org": { "org_id": "org_stub_1", "slug": "acme" }
                                }),
                            )
                        }
                    };
                    write_json_response(&mut stream, status, &body).await;
                    return;
                }

                // All other routes require bearer auth matching `issued_token`
                let expected_auth = {
                    let guard = st.lock().unwrap();
                    format!("Bearer {}", guard.issued_token)
                };
                if req.auth.as_deref() != Some(expected_auth.as_str()) {
                    write_json_response(
                        &mut stream,
                        "401 Unauthorized",
                        &json!({
                            "error": "auth_required",
                            "message": "invalid or missing bearer token"
                        }),
                    )
                    .await;
                    return;
                }

                match (req.method.as_str(), path) {
                    ("GET", "/v1/status") => {
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "schema_version": 1,
                                "ok": true,
                                "org": { "org_id": "org_stub_1", "slug": "acme", "plan_tier": "pro" },
                                "wallet": {
                                    "credits_posted_ns": 1_000_000_000_i64,
                                    "debits_posted_ns": 0_i64,
                                    "debits_pending_ns": 0_i64,
                                    "available_ns": 1_000_000_000_i64,
                                    "available_usd": 1.0,
                                    "held_usd": 0.0
                                },
                                "workspaces": [{
                                    "workspace_id": "ws_stub_default",
                                    "org_id": "org_stub_1",
                                    "org_slug": "acme",
                                    "slug": "default",
                                    "disk_mode": "durable",
                                    "status": "ready",
                                    "active_lease_hours": 0.0,
                                    "disk_used_bytes": 0,
                                    "urls": { "workspace_subdomain": "https://default--acme.starness.run" }
                                }]
                            }),
                        )
                        .await;
                    }
                    ("GET", "/v1/workspaces") => {
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "workspaces": [{
                                    "workspace_id": "ws_stub_default",
                                    "slug": "default",
                                    "status": "ready"
                                }]
                            }),
                        )
                        .await;
                    }
                    ("POST", "/v1/workspaces/ws_stub_default/deployments") => {
                        let missing: Vec<String> = {
                            let guard = st.lock().unwrap();
                            guard
                                .required_deploy_secrets
                                .iter()
                                .filter(|name| !guard.secrets.contains_key(*name))
                                .cloned()
                                .collect()
                        };
                        if !missing.is_empty() {
                            let query_list = missing.join(",");
                            write_json_response(
                                &mut stream,
                                "422 Unprocessable Entity",
                                &json!({
                                    "error": "missing_secrets",
                                    "message": format!("workspace is missing required secret(s): {query_list}"),
                                    "missing": missing,
                                    "secrets_url": format!("https://app.starness.cloud/acme/default/secrets?required={query_list}")
                                }),
                            )
                            .await;
                        } else {
                            write_json_response(
                                &mut stream,
                                "201 Created",
                                &json!({
                                    "schema_version": 1,
                                    "ok": true,
                                    "deployment_id": "dep_stub_2",
                                    "workspace_id": "ws_stub_default",
                                    "version": 2,
                                    "machines": ["hello_cloud"],
                                    "reloaded_in_place": true
                                }),
                            )
                            .await;
                        }
                    }
                    ("GET", "/v1/workspaces/ws_stub_default/secrets") => {
                        let list: Vec<Value> = {
                            let guard = st.lock().unwrap();
                            guard
                                .secrets
                                .iter()
                                .map(|(name, (_val, kind))| {
                                    json!({
                                        "name": name,
                                        "kind": kind,
                                        "updated_at": "2026-12-23T00:00:00Z"
                                    })
                                })
                                .collect()
                        };
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({ "secrets": list }),
                        )
                        .await;
                    }
                    ("PUT", p) if p.starts_with("/v1/workspaces/ws_stub_default/secrets/") => {
                        let name = p
                            .trim_start_matches("/v1/workspaces/ws_stub_default/secrets/")
                            .to_owned();
                        let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                        let val = body["value"].as_str().unwrap_or("").to_owned();
                        let kind = body["kind"].as_str().unwrap_or("workflow").to_owned();
                        st.lock().unwrap().secrets.insert(name.clone(), (val, kind.clone()));
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "name": name,
                                "kind": kind,
                                "stored": true
                            }),
                        )
                        .await;
                    }
                    ("DELETE", p) if p.starts_with("/v1/workspaces/ws_stub_default/secrets/") => {
                        let name = p
                            .trim_start_matches("/v1/workspaces/ws_stub_default/secrets/")
                            .to_owned();
                        let existed = st.lock().unwrap().secrets.remove(&name).is_some();
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({ "name": name, "deleted": existed }),
                        )
                        .await;
                    }
                    ("POST", p)
                        if p.starts_with("/v1/workspaces/ws_stub_default/machines/")
                            && p.ends_with("/events") =>
                    {
                        let trimmed = p
                            .trim_start_matches("/v1/workspaces/ws_stub_default/machines/")
                            .trim_end_matches("/events");
                        let parts: Vec<&str> = trimmed.split('/').collect();
                        let machine = parts.first().copied().unwrap_or("").to_owned();
                        let inst_id = parts.get(2).copied().unwrap_or("").to_owned();
                        let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                        st.lock()
                            .unwrap()
                            .sent_events
                            .push((machine.clone(), inst_id.clone(), body.clone()));
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "id": inst_id,
                                "machine": machine,
                                "status": "active",
                                "accepted_event": body["type"]
                            }),
                        )
                        .await;
                    }
                    ("GET", "/v1/workspaces/ws_stub_default/triggers") => {
                        let list: Vec<Value> = st.lock().unwrap().triggers.values().cloned().collect();
                        write_json_response(&mut stream, "200 OK", &json!({ "triggers": list })).await;
                    }
                    ("POST", "/v1/workspaces/ws_stub_default/triggers") => {
                        let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                        let id = format!("trg_{}", st.lock().unwrap().triggers.len() + 1);
                        let record = json!({
                            "trigger_id": id,
                            "kind": body["kind"],
                            "machine": body["machine"],
                            "event": body.get("event"),
                            "preset": body.get("preset"),
                            "webhook_url": format!("https://api.starness.cloud/hooks/{id}")
                        });
                        st.lock().unwrap().triggers.insert(id, record.clone());
                        write_json_response(&mut stream, "201 Created", &record).await;
                    }
                    ("DELETE", p) if p.starts_with("/v1/workspaces/ws_stub_default/triggers/") => {
                        let id = p.trim_start_matches("/v1/workspaces/ws_stub_default/triggers/");
                        let removed = st.lock().unwrap().triggers.remove(id).is_some();
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({ "trigger_id": id, "deleted": removed }),
                        )
                        .await;
                    }
                    ("GET", "/v1/workspaces/ws_stub_default/domains") => {
                        let list: Vec<Value> = st.lock().unwrap().domains.values().cloned().collect();
                        write_json_response(&mut stream, "200 OK", &json!({ "domains": list })).await;
                    }
                    ("POST", "/v1/workspaces/ws_stub_default/domains") => {
                        let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                        let host = body["hostname"].as_str().unwrap_or("").to_owned();
                        let record = json!({
                            "hostname": host,
                            "machine": body.get("machine"),
                            "status": "pending_dns",
                            "cname_target": "cname.starness.run"
                        });
                        st.lock().unwrap().domains.insert(host, record.clone());
                        write_json_response(&mut stream, "201 Created", &record).await;
                    }
                    ("POST", p)
                        if p.starts_with("/v1/workspaces/ws_stub_default/domains/")
                            && p.ends_with("/verify") =>
                    {
                        let host = p
                            .trim_start_matches("/v1/workspaces/ws_stub_default/domains/")
                            .trim_end_matches("/verify")
                            .to_owned();
                        {
                            let mut guard = st.lock().unwrap();
                            if let Some(entry) = guard.domains.get_mut(&host) {
                                entry["status"] = json!("verified");
                            }
                        }
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({ "hostname": host, "verified": true, "status": "verified" }),
                        )
                        .await;
                    }
                    ("DELETE", p) if p.starts_with("/v1/workspaces/ws_stub_default/domains/") => {
                        let host = p.trim_start_matches("/v1/workspaces/ws_stub_default/domains/");
                        let removed = st.lock().unwrap().domains.remove(host).is_some();
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            &json!({ "hostname": host, "deleted": removed }),
                        )
                        .await;
                    }
                    ("POST", "/v1/workspaces/ws_stub_default/exec") => {
                        let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                        let cmd: Vec<String> = body["cmd"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if cmd.first().map(String::as_str) == Some("exit42") {
                            write_json_response(
                                &mut stream,
                                "200 OK",
                                &json!({
                                    "exit_code": 42,
                                    "stdout": "",
                                    "stderr": "simulated failure\n"
                                }),
                            )
                            .await;
                        } else {
                            write_json_response(
                                &mut stream,
                                "200 OK",
                                &json!({
                                    "exit_code": 0,
                                    "stdout": format!("ran: {}\n", cmd.join(" ")),
                                    "stderr": ""
                                }),
                            )
                            .await;
                        }
                    }
                    _ => {
                        write_json_response(
                            &mut stream,
                            "404 Not Found",
                            &json!({
                                "error": "not_found",
                                "message": format!("unhandled stub route {} {}", req.method, req.target)
                            }),
                        )
                        .await;
                    }
                }
            });
        }
    });

    StatefulStubServer {
        base_url: format!("http://{addr}"),
        state,
        abort_handle: handle.abort_handle(),
    }
}

#[tokio::test]
async fn login_device_flow_polls_stores_token_in_stub_keyring_and_logout_clears_it() {
    let dir = temp_dir("login-flow");
    let keychain_file = dir.join("mock_keychain.json");
    let issued_token = "st_pat_device_flow_secret_token_987654321".to_owned();

    let server = start_stateful_stub(StatefulStubData {
        issued_token: issued_token.clone(),
        ..Default::default()
    })
    .await;

    // 1. `starness login --no-browser --json` polls authorization_pending -> slow_down -> 200
    let base_url = server.base_url.clone();
    let kc = keychain_file.clone();
    let login_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args(["login", "--no-browser", "--json"])
            .env_remove("STARNESS_CLOUD_TOKEN")
            .env("STARNESS_CLOUD_URL", &base_url)
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &kc)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let login_stdout = String::from_utf8_lossy(&login_out.stdout);
    let login_stderr = String::from_utf8_lossy(&login_out.stderr);
    assert!(
        login_out.status.success(),
        "login failed: stderr={login_stderr} stdout={login_stdout}"
    );
    assert!(
        !login_stdout.contains(&issued_token) && !login_stderr.contains(&issued_token),
        "login output must never leak plaintext bearer token"
    );
    let login_json: Value = serde_json::from_str(login_stdout.trim()).unwrap();
    assert_eq!(login_json["schema_version"], 1);
    assert_eq!(login_json["ok"], true);
    assert_eq!(login_json["authenticated"], true);
    assert_eq!(login_json["service"], "starness.cloud");
    assert_eq!(server.state.lock().unwrap().device_polls, 3);

    // 2. `starness login --status --json` reports authenticated from keyring
    let base_url = server.base_url.clone();
    let kc = keychain_file.clone();
    let status_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args(["login", "--status", "--json"])
            .env_remove("STARNESS_CLOUD_TOKEN")
            .env("STARNESS_CLOUD_URL", &base_url)
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &kc)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(status_out.status.success());
    let status_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&status_out.stdout).trim()).unwrap();
    assert_eq!(status_json["schema_version"], 1);
    assert_eq!(status_json["authenticated"], true);
    assert_eq!(status_json["source"], "keyring");

    // 3. `starness cloud status --json` authenticates via keyring without STARNESS_CLOUD_TOKEN
    let base_url = server.base_url.clone();
    let kc = keychain_file.clone();
    let cloud_status_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args(["cloud", "status", "--json"])
            .env_remove("STARNESS_CLOUD_TOKEN")
            .env("STARNESS_CLOUD_URL", &base_url)
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &kc)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(cloud_status_out.status.success());
    let cs_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&cloud_status_out.stdout).trim()).unwrap();
    assert_eq!(cs_json["schema_version"], 1);
    assert_eq!(cs_json["ok"], true);
    assert_eq!(cs_json["org"]["slug"], "acme");

    // 4. `starness logout --json` clears keyring token; subsequent status fails with auth_required
    let kc = keychain_file.clone();
    let logout_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args(["logout", "--json"])
            .env_remove("STARNESS_CLOUD_TOKEN")
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &kc)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(logout_out.status.success());
    let logout_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&logout_out.stdout).trim()).unwrap();
    assert_eq!(logout_json["schema_version"], 1);
    assert_eq!(logout_json["logged_out"], true);
    assert_eq!(logout_json["removed"], true);

    let base_url = server.base_url.clone();
    let kc = keychain_file.clone();
    let after_logout = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args(["cloud", "status", "--json"])
            .env_remove("STARNESS_CLOUD_TOKEN")
            .env("STARNESS_CLOUD_URL", &base_url)
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &kc)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(after_logout.status.code(), Some(1));
    let err_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&after_logout.stdout).trim()).unwrap();
    assert_eq!(err_json["schema_version"], 1);
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["error"], "auth_required");

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn login_device_flow_surfaces_expired_token_json_error() {
    let dir = temp_dir("login-expired");
    let keychain_file = dir.join("mock_keychain.json");
    let server = start_stateful_stub(StatefulStubData {
        expire_device: true,
        issued_token: "unused".to_owned(),
        ..Default::default()
    })
    .await;

    let base_url = server.base_url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args(["login", "--no-browser", "--json"])
            .env_remove("STARNESS_CLOUD_TOKEN")
            .env("STARNESS_CLOUD_URL", &base_url)
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &keychain_file)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let parsed: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"], "expired_token");

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deploy_422_missing_secrets_remediation_and_secrets_crud_never_leak_values() {
    let dir = temp_dir("secrets-and-422");
    let entry = dir.join("hello.star");
    fs::write(&entry, "X = 1\n").unwrap();

    let token = "st_pat_secrets_stub_token";
    let server = start_stateful_stub(StatefulStubData {
        issued_token: token.to_owned(),
        required_deploy_secrets: vec!["LINEAR_API_KEY".to_owned()],
        ..Default::default()
    })
    .await;

    // 1. Deploy fails with 422 missing_secrets + secrets_url + next_steps
    let base_url = server.base_url.clone();
    let entry_str = entry.display().to_string();
    let deploy_422 = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "deploy",
                &entry_str,
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(deploy_422.status.code(), Some(1));
    let err_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&deploy_422.stdout).trim()).unwrap();
    assert_eq!(err_json["schema_version"], 1);
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["error"], "missing_secrets");
    assert_eq!(err_json["status"], 422);
    assert_eq!(err_json["missing"], json!(["LINEAR_API_KEY"]));
    assert!(
        err_json["secrets_url"]
            .as_str()
            .unwrap()
            .contains("LINEAR_API_KEY")
    );
    assert!(!err_json["next_steps"].as_array().unwrap().is_empty());

    // 2. Store secret via `--from-env`; plaintext value must never appear in stdout or stderr
    let secret_env_val = "lin_api_ultra_secret_value_do_not_print_123";
    let base_url = server.base_url.clone();
    let set_env_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "secrets",
                "set",
                "LINEAR_API_KEY",
                "--from-env",
                "TEST_LINEAR_SECRET",
                "--kind",
                "workflow",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .env("TEST_LINEAR_SECRET", secret_env_val)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(set_env_out.status.success());
    let set_stdout = String::from_utf8_lossy(&set_env_out.stdout);
    let set_stderr = String::from_utf8_lossy(&set_env_out.stderr);
    assert!(!set_stdout.contains(secret_env_val));
    assert!(!set_stderr.contains(secret_env_val));
    let set_json: Value = serde_json::from_str(set_stdout.trim()).unwrap();
    assert_eq!(set_json["schema_version"], 1);
    assert_eq!(set_json["ok"], true);
    assert_eq!(
        server.state.lock().unwrap().secrets.get("LINEAR_API_KEY"),
        Some(&(secret_env_val.to_owned(), "workflow".to_owned()))
    );

    // 3. Store BYOK secret via stdin; plaintext value must never appear in stdout or stderr
    let byok_val = "sk-byok-super-secret-stdin-value-999";
    let base_url = server.base_url.clone();
    let set_stdin_out = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(starness_bin())
            .args([
                "cloud",
                "secrets",
                "set",
                "OPENAI_API_KEY",
                "--kind",
                "byok",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{byok_val}\n").as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();
    assert!(set_stdin_out.status.success());
    let stdin_stdout = String::from_utf8_lossy(&set_stdin_out.stdout);
    let stdin_stderr = String::from_utf8_lossy(&set_stdin_out.stderr);
    assert!(!stdin_stdout.contains(byok_val));
    assert!(!stdin_stderr.contains(byok_val));
    assert_eq!(
        server.state.lock().unwrap().secrets.get("OPENAI_API_KEY"),
        Some(&(byok_val.to_owned(), "byok".to_owned()))
    );

    // 4. List secrets returns metadata only (zero plaintext values)
    let base_url = server.base_url.clone();
    let list_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "secrets",
                "list",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(!list_stdout.contains(secret_env_val));
    assert!(!list_stdout.contains(byok_val));
    let list_json: Value = serde_json::from_str(list_stdout.trim()).unwrap();
    assert_eq!(list_json["schema_version"], 1);
    assert_eq!(list_json["secrets"].as_array().unwrap().len(), 2);

    // 5. Re-running deploy now succeeds!
    let base_url = server.base_url.clone();
    let entry_str = entry.display().to_string();
    let deploy_ok = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "deploy",
                &entry_str,
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(deploy_ok.status.success());
    let ok_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&deploy_ok.stdout).trim()).unwrap();
    assert_eq!(ok_json["schema_version"], 1);
    assert_eq!(ok_json["ok"], true);
    assert_eq!(ok_json["deployment_id"], "dep_stub_2");

    // 6. Delete secret removes it from stub state
    let base_url = server.base_url.clone();
    let del_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "secrets",
                "delete",
                "OPENAI_API_KEY",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(del_out.status.success());
    assert!(!server.state.lock().unwrap().secrets.contains_key("OPENAI_API_KEY"));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cloud_send_triggers_domains_and_exec_end_to_end() {
    let token = "st_pat_ops_stub_token";
    let server = start_stateful_stub(StatefulStubData {
        issued_token: token.to_owned(),
        ..Default::default()
    })
    .await;

    // 1. `cloud send`
    let base_url = server.base_url.clone();
    let send_out = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "send",
                "hello_cloud",
                "inst_42",
                "APPROVE",
                "--payload",
                r#"{"reviewer":"alice"}"#,
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(send_out.status.success());
    let send_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&send_out.stdout).trim()).unwrap();
    assert_eq!(send_json["schema_version"], 1);
    assert_eq!(send_json["ok"], true);
    assert_eq!(send_json["accepted_event"], "APPROVE");
    {
        let guard = server.state.lock().unwrap();
        assert_eq!(guard.sent_events.len(), 1);
        assert_eq!(guard.sent_events[0].2["reviewer"], "alice");
    }

    // 2. `cloud triggers create` -> `list` -> `delete`
    let base_url = server.base_url.clone();
    let trg_create = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "triggers",
                "create",
                "--machine",
                "hello_cloud",
                "--event",
                "PR_OPENED",
                "--preset",
                "github",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(trg_create.status.success());
    let trg_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&trg_create.stdout).trim()).unwrap();
    assert_eq!(trg_json["schema_version"], 1);
    let trg_id = trg_json["trigger_id"].as_str().unwrap().to_owned();

    let base_url = server.base_url.clone();
    let trg_list = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "triggers",
                "list",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(trg_list.status.success());
    let trg_list_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&trg_list.stdout).trim()).unwrap();
    assert_eq!(trg_list_json["triggers"].as_array().unwrap().len(), 1);

    let base_url = server.base_url.clone();
    let trg_del = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "triggers",
                "delete",
                &trg_id,
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(trg_del.status.success());
    assert!(server.state.lock().unwrap().triggers.is_empty());

    // 3. `cloud domains add` -> `list` -> `verify` -> `delete`
    let base_url = server.base_url.clone();
    let dom_add = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "domains",
                "add",
                "workflows.example.com",
                "--machine",
                "hello_cloud",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(dom_add.status.success());

    let base_url = server.base_url.clone();
    let dom_verify = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "domains",
                "verify",
                "workflows.example.com",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(dom_verify.status.success());
    let verify_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&dom_verify.stdout).trim()).unwrap();
    assert_eq!(verify_json["schema_version"], 1);
    assert_eq!(verify_json["verified"], true);

    let base_url = server.base_url.clone();
    let dom_del = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "domains",
                "delete",
                "workflows.example.com",
                "--workspace",
                "ws_stub_default",
                "--json",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(dom_del.status.success());
    assert!(server.state.lock().unwrap().domains.is_empty());

    // 4. `cloud exec` success + non-zero exit code propagation
    let base_url = server.base_url.clone();
    let exec_ok = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "exec",
                "--workspace",
                "ws_stub_default",
                "--json",
                "--",
                "id",
                "-un",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(exec_ok.status.code(), Some(0));
    let exec_ok_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&exec_ok.stdout).trim()).unwrap();
    assert_eq!(exec_ok_json["schema_version"], 1);
    assert_eq!(exec_ok_json["ok"], true);
    assert_eq!(exec_ok_json["stdout"], "ran: id -un\n");

    let base_url = server.base_url.clone();
    let exec_fail = tokio::task::spawn_blocking(move || {
        Command::new(starness_bin())
            .args([
                "cloud",
                "exec",
                "--workspace",
                "ws_stub_default",
                "--json",
                "--",
                "exit42",
            ])
            .env("STARNESS_CLOUD_TOKEN", token)
            .env("STARNESS_CLOUD_URL", &base_url)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(exec_fail.status.code(), Some(42));
    let exec_fail_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&exec_fail.stdout).trim()).unwrap();
    assert_eq!(exec_fail_json["schema_version"], 1);
    assert_eq!(exec_fail_json["ok"], false);
    assert_eq!(exec_fail_json["exit_code"], 42);
}

#[tokio::test]
async fn console_and_top_level_alias_bridge_websocket_pty_with_bearer_auth() {
    let token = "st_pat_console_ws_token";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_paths = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_clone = Arc::clone(&seen_paths);

    let ws_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let seen_inner = Arc::clone(&seen_clone);
            #[allow(clippy::result_large_err)]
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &WsRequest, resp: WsResponse| {
                    let path = req.uri().path().to_owned();
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    seen_inner.lock().unwrap().push((path, auth));
                    Ok(resp)
                },
            )
            .await
            .unwrap();

            while let Some(Ok(msg)) = ws.next().await {
                if let WsMessage::Binary(bytes) = msg {
                    let text = String::from_utf8_lossy(&bytes);
                    ws.send(WsMessage::Binary(format!("pty:{text}").into_bytes().into()))
                        .await
                        .unwrap();
                    if text.contains("exit") {
                        ws.send(WsMessage::Close(None)).await.unwrap();
                        break;
                    }
                }
            }
        }
    });

    for args in [
        vec!["cloud", "console", "--workspace", "ws_stub_default"],
        vec!["console", "--workspace", "ws_stub_default"],
    ] {
        let base_url = format!("http://{addr}");
        let out = tokio::task::spawn_blocking(move || {
            let mut child = Command::new(starness_bin())
                .args(&args)
                .env("STARNESS_CLOUD_TOKEN", token)
                .env("STARNESS_CLOUD_URL", &base_url)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"whoami\nexit\n")
                .unwrap();
            child.wait_with_output().unwrap()
        })
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "console failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("pty:whoami\n"), "stdout was: {stdout:?}");
    }

    ws_task.await.unwrap();
    let seen = seen_paths.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for (path, auth) in seen.iter() {
        assert_eq!(path, "/v1/workspaces/ws_stub_default/console");
        assert_eq!(auth.as_deref(), Some("Bearer st_pat_console_ws_token"));
    }
}
