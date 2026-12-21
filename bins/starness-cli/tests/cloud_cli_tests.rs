use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
                                    "sprite_name": "st-ws-mock",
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
                                "sprite_name": "st-ws-mock",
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
                                "sprite_name": format!("st-ws-{slug}"),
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
    ];

    for args in cases {
        let out = Command::new(starness_bin())
            .args(&args)
            .env_remove("STARNESS_CLOUD_TOKEN")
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
