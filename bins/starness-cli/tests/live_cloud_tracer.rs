use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::AbortHandle;

const REMOTE_CTRL_PORT: u16 = 18082;

const GUEST_HTTP_RELAY_PY: &str = r#"#!/usr/bin/env python3
import http.server, itertools, json, queue, socketserver, threading

req_seq = itertools.count(1)
pending_reqs = queue.Queue()
resp_queues = {}
qlock = threading.Lock()

class ThreadedServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True

class GuestGatewayHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a):
        pass
    def _handle(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length) if length > 0 else b""
        rid = next(req_seq)
        rq = queue.Queue()
        with qlock:
            resp_queues[rid] = rq
        hdrs = {
            k: v
            for k, v in self.headers.items()
            if k.lower() not in ("host", "connection", "content-length", "transfer-encoding")
        }
        pending_reqs.put({
            "id": rid,
            "method": self.command,
            "path": self.path,
            "headers": hdrs,
            "body_hex": body.hex(),
        })
        try:
            head = rq.get(timeout=45)
            status = int(head.get("status", 502))
            ct = head.get("content_type", "application/json")
            is_sse = "text/event-stream" in ct
            self.send_response(status)
            self.send_header("Content-Type", ct)
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            if not is_sse:
                chunks = []
                while True:
                    m = rq.get(timeout=45)
                    if m.get("kind") == "end":
                        break
                    if m.get("kind") == "chunk":
                        chunks.append(bytes.fromhex(m["hex"]))
                full = b"".join(chunks)
                self.send_header("Content-Length", str(len(full)))
                self.end_headers()
                self.wfile.write(full)
                self.wfile.flush()
            else:
                self.end_headers()
                self.wfile.flush()
                while True:
                    m = rq.get(timeout=45)
                    if m.get("kind") == "end":
                        break
                    if m.get("kind") == "chunk":
                        self.wfile.write(bytes.fromhex(m["hex"]))
                        self.wfile.flush()
        finally:
            self.close_connection = True
            with qlock:
                resp_queues.pop(rid, None)
    do_GET = _handle
    do_POST = _handle

class ControlHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a):
        pass
    def _reply(self, code, obj=None):
        b = json.dumps(obj).encode("utf-8") if obj is not None else b""
        self.send_response(code)
        if obj is not None:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.send_header("Connection", "close")
        self.end_headers()
        if b:
            self.wfile.write(b)
        self.close_connection = True
    def do_GET(self):
        if self.path == "/_health":
            return self._reply(200, {"ok": True})
        if self.path == "/_poll":
            try:
                item = pending_reqs.get(timeout=5.0)
                return self._reply(200, item)
            except queue.Empty:
                return self._reply(204)
        return self._reply(404, {"error": "not_found"})
    def do_POST(self):
        if self.path == "/_push":
            length = int(self.headers.get("Content-Length", "0"))
            msg = json.loads(self.rfile.read(length).decode("utf-8"))
            rid = msg.get("id")
            with qlock:
                rq = resp_queues.get(rid)
            if rq is not None:
                rq.put(msg)
            return self._reply(200, {"ok": True})
        return self._reply(404, {"error": "not_found"})

gw_srv = ThreadedServer(("127.0.0.1", 18081), GuestGatewayHandler)
ctrl_srv = ThreadedServer(("0.0.0.0", 18082), ControlHandler)
threading.Thread(target=gw_srv.serve_forever, daemon=True).start()
ctrl_srv.serve_forever()
"#;

fn starness_bin() -> &'static str {
    env!("CARGO_BIN_EXE_starness")
}

fn resolve_tool(env_var: &str, fallbacks: &[&str], which_name: &str) -> PathBuf {
    if let Ok(custom) = std::env::var(env_var)
        && !custom.trim().is_empty()
    {
        let p = PathBuf::from(custom);
        if p.exists() {
            return p;
        }
    }
    for f in fallbacks {
        let p = PathBuf::from(f);
        if p.exists() {
            return p;
        }
    }
    let out = Command::new("which")
        .arg(which_name)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed running `which {which_name}`: {e}"));
    assert!(
        out.status.success(),
        "required tool `{which_name}` not found (override with `{env_var}`)"
    );
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

fn pick_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

fn run_psql(psql: &Path, db_url: &str, sql: &str) -> String {
    let out = Command::new(psql)
        .args(["-v", "ON_ERROR_STOP=1", "-tA", db_url, "-c", sql])
        .stdin(Stdio::null())
        .output()
        .expect("execute psql");
    assert!(
        out.status.success(),
        "psql failed for `{sql}`:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn mint_sprites_token(sprite_cli: &Path, org: &str, body: &Value) -> String {
    let payload = serde_json::to_string(body).unwrap();
    let out = Command::new(sprite_cli)
        .args([
            "-o",
            org,
            "api",
            "/v1/tokens/attenuate",
            "--",
            "-sS",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-d",
            &payload,
        ])
        .stdin(Stdio::null())
        .output()
        .expect("execute sprite api /v1/tokens/attenuate");
    assert!(
        out.status.success(),
        "sprite token attenuate failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json_line = stdout
        .lines()
        .rev()
        .find(|ln| ln.trim_start().starts_with('{'))
        .expect("JSON response from /v1/tokens/attenuate");
    let parsed: Value = serde_json::from_str(json_line).unwrap();
    parsed["token"]
        .as_str()
        .expect("token string in attenuate response")
        .to_owned()
}

fn run_cli_piped_jq(
    args: &[&str],
    cloud_url: &str,
    pat_token: &str,
    jq_filter: &str,
) -> (Value, Duration) {
    let t0 = Instant::now();
    let out = Command::new(starness_bin())
        .args(args)
        .env("STARNESS_CLOUD_URL", cloud_url)
        .env("STARNESS_CLOUD_TOKEN", pat_token)
        .stdin(Stdio::null())
        .output()
        .expect("spawn starness cli");
    let elapsed = t0.elapsed();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "starness {args:?} failed (exit={:?}):\nstdout: {stdout}\nstderr: {stderr}",
        out.status.code()
    );

    let mut jq = Command::new("jq")
        .args(["-e", jq_filter])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn jq");
    {
        use std::io::Write;
        jq.stdin
            .as_mut()
            .unwrap()
            .write_all(stdout.as_bytes())
            .unwrap();
    }
    let jq_out = jq.wait_with_output().unwrap();
    assert!(
        jq_out.status.success(),
        "jq -e `{jq_filter}` failed on stdout of {args:?}:\nstdout: {stdout}\njq stderr: {}",
        String::from_utf8_lossy(&jq_out.stderr)
    );

    let parsed: Value = serde_json::from_str(stdout.trim()).expect("valid JSON stdout");
    (parsed, elapsed)
}

async fn list_tb03_sprites(http: &reqwest::Client, api_url: &str, org_token: &str) -> Vec<String> {
    let list_url = format!("{}/v1/sprites?prefix=tb03-", api_url.trim_end_matches('/'));
    let resp = http
        .get(&list_url)
        .bearer_auth(org_token)
        .header("Sprites-Api-Version", "2026-12-01")
        .send()
        .await
        .expect("list tb03- sprites");
    assert!(
        resp.status().is_success(),
        "list tb03- sprites failed: {}",
        resp.status()
    );
    let val: Value = resp.json().await.expect("list tb03- sprites json");
    val.get("sprites")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|sp| sp.get("name").and_then(Value::as_str).map(str::to_owned))
                .filter(|name| name.starts_with("tb03-"))
                .collect()
        })
        .unwrap_or_default()
}

fn drop_test_database(psql: &Path, admin_db_url: &str, db_name: &str) {
    let _ = Command::new(psql)
        .args([
            "-v",
            "ON_ERROR_STOP=0",
            admin_db_url,
            "-c",
            &format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{db_name}' AND pid <> pg_backend_pid();"
            ),
            "-c",
            &format!("DROP DATABASE IF EXISTS {db_name};"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

async fn sweep_tb03_sprites(api_url: &str, org_token: &str, sprite_cli: &Path, org: &str) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let list_url = format!("{}/v1/sprites?prefix=tb03-", api_url.trim_end_matches('/'));
    if let Ok(resp) = http
        .get(&list_url)
        .bearer_auth(org_token)
        .header("Sprites-Api-Version", "2026-12-01")
        .send()
        .await
        && resp.status().is_success()
        && let Ok(val) = resp.json::<Value>().await
        && let Some(sprites) = val.get("sprites").and_then(Value::as_array)
    {
        for sp in sprites {
            if let Some(name) = sp.get("name").and_then(Value::as_str)
                && name.starts_with("tb03-")
            {
                let del_url = format!("{}/v1/sprites/{name}", api_url.trim_end_matches('/'));
                let _ = http
                    .delete(&del_url)
                    .bearer_auth(org_token)
                    .header("Sprites-Api-Version", "2026-12-01")
                    .send()
                    .await;
                let _ = Command::new(sprite_cli)
                    .args(["destroy", "--force", "-o", org, name])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

struct LiveTracerGuard {
    api_url: String,
    org_token: String,
    sprite_cli: PathBuf,
    sprites_org: String,
    psql: PathBuf,
    admin_db_url: String,
    db_name: String,
    bundle_dir: PathBuf,
    children: Vec<Child>,
    stop_relay: Arc<AtomicBool>,
    abort_handles: Vec<AbortHandle>,
    cleaned: bool,
}

impl LiveTracerGuard {
    async fn finish(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        self.stop_relay.store(true, Ordering::SeqCst);
        for h in self.abort_handles.drain(..) {
            h.abort();
        }
        for mut child in self.children.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        sweep_tb03_sprites(
            &self.api_url,
            &self.org_token,
            &self.sprite_cli,
            &self.sprites_org,
        )
        .await;
        drop_test_database(&self.psql, &self.admin_db_url, &self.db_name);
        let _ = fs::remove_dir_all(&self.bundle_dir);
    }
}

impl Drop for LiveTracerGuard {
    fn drop(&mut self) {
        self.stop_relay.store(true, Ordering::SeqCst);
        for h in self.abort_handles.drain(..) {
            h.abort();
        }
        for mut child in self.children.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        let api_url = self.api_url.clone();
        let org_token = self.org_token.clone();
        let sprite_cli = self.sprite_cli.clone();
        let sprites_org = self.sprites_org.clone();
        let _ = std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(sweep_tb03_sprites(
                    &api_url,
                    &org_token,
                    &sprite_cli,
                    &sprites_org,
                ));
            }
        })
        .join();
        drop_test_database(&self.psql, &self.admin_db_url, &self.db_name);
        let _ = fs::remove_dir_all(&self.bundle_dir);
    }
}

async fn start_mock_fireworks_upstream() -> (u16, AbortHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 4096];
                let header_end;
                loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf[..header_end]);
                let mut content_len = 0_usize;
                for ln in head.lines() {
                    if let Some((k, v)) = ln.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                while buf.len() < header_end + content_len {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body: Value =
                    serde_json::from_slice(&buf[header_end..header_end + content_len])
                        .unwrap_or(json!({}));
                let model = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("accounts/fireworks/models/llama-v3p1-8b-instruct")
                    .to_owned();
                let chunks = [
                    json!({
                        "id": "chatcmpl-tb03-live",
                        "object": "chat.completion.chunk",
                        "created": 1797600000,
                        "model": model,
                        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "TB-03 CLI tracer "}, "finish_reason": null}]
                    }),
                    json!({
                        "id": "chatcmpl-tb03-live",
                        "object": "chat.completion.chunk",
                        "created": 1797600000,
                        "model": model,
                        "choices": [{"index": 0, "delta": {"content": "end-to-end verified live."}, "finish_reason": "stop"}]
                    }),
                    json!({
                        "id": "chatcmpl-tb03-live",
                        "object": "chat.completion.chunk",
                        "created": 1797600000,
                        "model": model,
                        "choices": [],
                        "usage": {"prompt_tokens": 28, "completion_tokens": 14, "total_tokens": 42}
                    }),
                ];
                let mut sse = String::new();
                for c in chunks {
                    sse.push_str(&format!("data: {c}\n\n"));
                }
                sse.push_str("data: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });
    (port, handle.abort_handle())
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let byte = u8::from_str_radix(&s[i..i + 2], 16).ok()?;
        out.push(byte);
    }
    Some(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

async fn start_in_sprite_gateway_relay(
    api_url: &str,
    sprite_name: &str,
    sprites_token: &str,
    local_gw_port: u16,
    stop_flag: Arc<AtomicBool>,
) -> Vec<AbortHandle> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .unwrap();
    let api_base = api_url.trim_end_matches('/');

    let write_resp = http
        .put(format!(
            "{api_base}/v1/sprites/{sprite_name}/fs/write?path=/var/tmp/http_relay.py&mode=0755"
        ))
        .bearer_auth(sprites_token)
        .header("Sprites-Api-Version", "2026-12-01")
        .header("Content-Type", "application/octet-stream")
        .body(GUEST_HTTP_RELAY_PY.as_bytes().to_vec())
        .send()
        .await
        .expect("upload /var/tmp/http_relay.py");
    assert!(
        write_resp.status().is_success(),
        "write http_relay.py failed: {}",
        write_resp.status()
    );

    let svc_body = json!({
        "desired_state": "running",
        "endpoint": { "port": REMOTE_CTRL_PORT, "protocol": "http" },
        "process": { "argv": ["/usr/bin/python3", "/var/tmp/http_relay.py"] },
        "restart": "always"
    });
    let svc_resp = http
        .put(format!("{api_base}/v1/sprites/{sprite_name}/services/gwrelay"))
        .bearer_auth(sprites_token)
        .header("Sprites-Api-Version", "2026-12-01")
        .json(&svc_body)
        .send()
        .await
        .expect("create gwrelay service");
    assert!(
        svc_resp.status().is_success(),
        "create gwrelay failed: {}",
        svc_resp.status()
    );
    let _ = svc_resp.text().await;

    let meta: Value = http
        .get(format!("{api_base}/v1/sprites/{sprite_name}"))
        .bearer_auth(sprites_token)
        .header("Sprites-Api-Version", "2026-12-01")
        .send()
        .await
        .expect("get sprite metadata")
        .json()
        .await
        .expect("sprite metadata json");
    let ctrl_url = meta
        .pointer("/services/gwrelay/public_url")
        .and_then(Value::as_str)
        .expect("gwrelay public_url")
        .trim_end_matches('/')
        .to_owned();

    let deadline = Instant::now() + Duration::from_secs(25);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Ok(resp) = http
            .get(format!("{ctrl_url}/_health"))
            .bearer_auth(sprites_token)
            .timeout(Duration::from_secs(4))
            .send()
            .await
            && resp.status().is_success()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(ready, "gwrelay {ctrl_url}/_health did not become ready");

    let mut handles = Vec::with_capacity(2);
    for _ in 0..2 {
        let poll_http = http.clone();
        let base_ctrl = ctrl_url.clone();
        let tok = sprites_token.to_owned();
        let stop = Arc::clone(&stop_flag);
        let join = tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let poll_res = poll_http
                    .get(format!("{base_ctrl}/_poll"))
                    .bearer_auth(&tok)
                    .timeout(Duration::from_secs(12))
                    .send()
                    .await;
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(resp) = poll_res else {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    continue;
                };
                if resp.status() != StatusCode::OK {
                    continue;
                }
                let Ok(item) = resp.json::<Value>().await else {
                    continue;
                };
                let fwd_http = poll_http.clone();
                let push_ctrl = base_ctrl.clone();
                let push_tok = tok.clone();
                tokio::spawn(async move {
                    let rid = item["id"].as_i64().unwrap_or(0);
                    let method_str = item["method"].as_str().unwrap_or("POST");
                    let path = item["path"].as_str().unwrap_or("/");
                    let body_bytes = item["body_hex"]
                        .as_str()
                        .and_then(hex_decode)
                        .unwrap_or_default();
                    let method =
                        reqwest::Method::from_bytes(method_str.as_bytes()).unwrap_or(reqwest::Method::POST);
                    let mut req = fwd_http.request(
                        method,
                        format!("http://127.0.0.1:{local_gw_port}{path}"),
                    );
                    if let Some(hdrs) = item.get("headers").and_then(Value::as_object) {
                        for (k, v) in hdrs {
                            if let Some(vs) = v.as_str() {
                                req = req.header(k.as_str(), vs);
                            }
                        }
                    }
                    if !body_bytes.is_empty() {
                        req = req.body(body_bytes);
                    }
                    match req.send().await {
                        Ok(mut resp) => {
                            let status = resp.status().as_u16();
                            let ct = resp
                                .headers()
                                .get(reqwest::header::CONTENT_TYPE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("application/json")
                                .to_owned();
                            let _ = fwd_http
                                .post(format!("{push_ctrl}/_push"))
                                .bearer_auth(&push_tok)
                                .json(&json!({ "id": rid, "kind": "head", "status": status, "content_type": ct }))
                                .send()
                                .await;
                            while let Ok(Some(chunk)) = resp.chunk().await {
                                let _ = fwd_http
                                    .post(format!("{push_ctrl}/_push"))
                                    .bearer_auth(&push_tok)
                                    .json(&json!({ "id": rid, "kind": "chunk", "hex": hex_encode(&chunk) }))
                                    .send()
                                    .await;
                            }
                            let _ = fwd_http
                                .post(format!("{push_ctrl}/_push"))
                                .bearer_auth(&push_tok)
                                .json(&json!({ "id": rid, "kind": "end" }))
                                .send()
                                .await;
                        }
                        Err(err) => {
                            let _ = fwd_http
                                .post(format!("{push_ctrl}/_push"))
                                .bearer_auth(&push_tok)
                                .json(&json!({ "id": rid, "kind": "head", "status": 502, "content_type": "application/json" }))
                                .send()
                                .await;
                            let err_hex =
                                hex_encode(json!({ "error": err.to_string() }).to_string().as_bytes());
                            let _ = fwd_http
                                .post(format!("{push_ctrl}/_push"))
                                .bearer_auth(&push_tok)
                                .json(&json!({ "id": rid, "kind": "chunk", "hex": err_hex }))
                                .send()
                                .await;
                            let _ = fwd_http
                                .post(format!("{push_ctrl}/_push"))
                                .bearer_auth(&push_tok)
                                .json(&json!({ "id": rid, "kind": "end" }))
                                .send()
                                .await;
                        }
                    }
                });
            }
        });
        handles.push(join.abort_handle());
    }
    handles
}

async fn wait_for_health(url: &str, timeout: Duration) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(resp) = http.get(url).send().await
            && resp.status().is_success()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    panic!("service health endpoint {url} did not become ready within {timeout:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires live TB-02 cloud services, Postgres 16, and Fly Sprites 2.0 auth"]
async fn live_tb03_cli_end_to_end_tracer_shot() {
    let sprites_api_url =
        std::env::var("SPRITES_API_URL").unwrap_or_else(|_| "https://api.sprites.dev".to_owned());
    let sprites_org = std::env::var("SPRITES_ORG").unwrap_or_else(|_| "starness".to_owned());
    let sprite_cli = resolve_tool("SPRITE_CLI", &["/Users/donnie/.local/bin/sprite"], "sprite");
    let psql = resolve_tool(
        "PSQL_BIN",
        &["/opt/homebrew/opt/postgresql@16/bin/psql", "/usr/local/bin/psql"],
        "psql",
    );
    let gw_bin = resolve_tool(
        "STARNESS_AI_GATEWAY_BIN",
        &["/Users/donnie/src/github.com/floodfx/worktrees/TB-02/target/release/starness-ai-gateway"],
        "starness-ai-gateway",
    );
    let cp_bin = resolve_tool(
        "STARNESS_CONTROL_PLANE_BIN",
        &["/Users/donnie/src/github.com/floodfx/worktrees/TB-02/target/release/starness-control-plane"],
        "starness-control-plane",
    );
    let linux_bin = PathBuf::from(
        std::env::var("STARNESS_LINUX_BIN_PATH")
            .unwrap_or_else(|_| "/tmp/starness-tb01-linux".to_owned()),
    );
    assert!(
        linux_bin.exists(),
        "Linux starness binary missing at {}",
        linux_bin.display()
    );

    let org_token = mint_sprites_token(&sprite_cli, &sprites_org, &json!({ "ttl": 900 }));
    let scoped_token = mint_sprites_token(
        &sprite_cli,
        &sprites_org,
        &json!({ "ttl": 3600, "mint_ttl": 3600, "name_prefix": "tb03-" }),
    );

    let admin_db_url = std::env::var("PG_ADMIN_URL")
        .unwrap_or_else(|_| "postgres:///postgres?host=/tmp&port=5432".to_owned());
    let unique_suffix = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    );
    let db_name = format!("starness_tb03_{unique_suffix}");
    let db_url = format!("postgres:///{db_name}?host=/tmp&port=5432");
    run_psql(&psql, &admin_db_url, &format!("CREATE DATABASE {db_name};"));

    let bundle_dir = std::env::temp_dir().join(format!("starness-tb03-bundle-{unique_suffix}"));
    fs::create_dir_all(&bundle_dir).unwrap();

    let stop_relay = Arc::new(AtomicBool::new(false));
    let mut guard = LiveTracerGuard {
        api_url: sprites_api_url.clone(),
        org_token: org_token.clone(),
        sprite_cli: sprite_cli.clone(),
        sprites_org: sprites_org.clone(),
        psql: psql.clone(),
        admin_db_url: admin_db_url.clone(),
        db_name: db_name.clone(),
        bundle_dir: bundle_dir.clone(),
        children: Vec::new(),
        stop_relay: Arc::clone(&stop_relay),
        abort_handles: Vec::new(),
        cleaned: false,
    };

    let (fw_key, fw_base_url) = if let Ok(real_key) = std::env::var("FIREWORKS_API_KEY")
        && !real_key.trim().is_empty()
    {
        (real_key, None)
    } else {
        let (up_port, up_abort) = start_mock_fireworks_upstream().await;
        guard.abort_handles.push(up_abort);
        (
            "fw_tb03_live_tracer_key".to_owned(),
            Some(format!("http://127.0.0.1:{up_port}/inference/v1")),
        )
    };

    let gw_port = pick_free_port();
    let cp_port = pick_free_port();

    let mut gw_cmd = Command::new(&gw_bin);
    gw_cmd
        .env("STARNESS_AI_GATEWAY_BIND", format!("127.0.0.1:{gw_port}"))
        .env("DATABASE_URL", &db_url)
        .env("FIREWORKS_API_KEY", &fw_key)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(ref base) = fw_base_url {
        gw_cmd.env("STARNESS_FIREWORKS_BASE_URL", base);
    }
    let gw_child = gw_cmd.spawn().expect("spawn starness-ai-gateway");
    guard.children.push(gw_child);
    wait_for_health(
        &format!("http://127.0.0.1:{gw_port}/health"),
        Duration::from_secs(20),
    )
    .await;

    let org_id = "org_tb03live0001";
    let pat_token = format!("st_pat_tb03live_{unique_suffix}_abcdef0123456789");
    let pat_prefix = &pat_token[..15];
    run_psql(
        &psql,
        &db_url,
        &format!(
            "INSERT INTO orgs (org_id, slug, display_name, plan_tier) VALUES ('{org_id}', 'tb03-acme', 'TB-03 Live Tracer', 'free'); \
             INSERT INTO wallet_accounts (tenant_id, credits_posted_ns, debits_posted_ns, debits_pending_ns) VALUES ('{org_id}', 1000000000, 0, 0); \
             INSERT INTO api_tokens (token_hash, token_kind, prefix, scopes, org_id) \
             VALUES (encode(sha256(convert_to('{pat_token}', 'UTF8')), 'hex'), 'pat', '{pat_prefix}', ARRAY['deploy','run','logs'], '{org_id}');"
        ),
    );

    let cp_child = Command::new(&cp_bin)
        .env("STARNESS_CONTROL_PLANE_BIND", format!("127.0.0.1:{cp_port}"))
        .env("DATABASE_URL", &db_url)
        .env("SPRITES_API_URL", &sprites_api_url)
        .env("SPRITES_API_TOKEN", &scoped_token)
        .env("STARNESS_AI_GATEWAY_PUBLIC_URL", "http://127.0.0.1:18081")
        .env("STARNESS_PUBLIC_API_URL", format!("http://127.0.0.1:{cp_port}"))
        .env("STARNESS_SPRITE_PREFIX", "tb03")
        .env("STARNESS_LINUX_BIN_PATH", &linux_bin)
        .env("STARNESS_DEV_EPHEMERAL_KEYS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn starness-control-plane");
    guard.children.push(cp_child);
    wait_for_health(
        &format!("http://127.0.0.1:{cp_port}/health"),
        Duration::from_secs(20),
    )
    .await;

    let cloud_url = format!("http://127.0.0.1:{cp_port}");

    // 1. starness cloud status --json
    let (status_json, _) = run_cli_piped_jq(
        &["cloud", "status", "--json"],
        &cloud_url,
        &pat_token,
        ".schema_version == 1 and .ok == true and .org.slug == \"tb03-acme\" and .wallet.available_ns == 1000000000",
    );
    eprintln!("[TB-03 LIVE] status ok: org={}", status_json["org"]["slug"]);

    // 2. Write 2-file .star bundle (`hello_fireworks.star` -> `lib/prompts.star`) + sibling `.ui.json` and run cold deploy
    let entry_file = bundle_dir.join("hello_fireworks.star");
    let lib_dir = bundle_dir.join("lib");
    fs::create_dir_all(&lib_dir).unwrap();
    let prompts_file = lib_dir.join("prompts.star");
    fs::write(
        &prompts_file,
        "DEFAULT_PROMPT = \"Verify TB-03 Starness Cloud CLI tracer (rev 1)\"\n",
    )
    .unwrap();
    fs::write(
        &entry_file,
        r#"load("@starness/llm", "invoke_llm", "llm_model", "llm_text")
load("lib/prompts.star", "DEFAULT_PROMPT")

S = state_space("asking", "completed", "failed")

Ctx = record(
    prompt = field(str, DEFAULT_PROMPT),
    reply = field(str, ""),
    error = field(str, ""),
)

chart = statechart(
    id = "hello_fireworks",
    description = "TB-03 live CLI tracer workflow",
    initial = S.asking,
    context = Ctx(),
    states = {
        S.asking: state(
            invoke = invoke_llm(
                id = "ask_gw",
                model = llm_model("fireworks-ai::accounts/fireworks/models/llama-v3p1-8b-instruct"),
                prompt = lambda ctx: ctx.prompt,
                stream = True,
                on_done = outcome(
                    target = S.completed,
                    assign = lambda ctx, ev: update(ctx, reply = llm_text(ev)),
                ),
                on_error = outcome(
                    target = S.failed,
                    assign = lambda ctx, ev: update(ctx, error = str(ev.get("error", "llm_failed"))),
                ),
            ),
        ),
        S.completed: final_state(),
        S.failed: final_state(),
    },
)
"#,
    )
    .unwrap();
    fs::write(
        bundle_dir.join("hello_fireworks.ui.json"),
        r#"{"machine": "hello_fireworks", "views": {}}"#,
    )
    .unwrap();

    let entry_str = entry_file.display().to_string();
    let (cold_deploy, cold_dur) = run_cli_piped_jq(
        &[
            "cloud",
            "deploy",
            &entry_str,
            "--create-workspace",
            "tracer",
            "--json",
        ],
        &cloud_url,
        &pat_token,
        ".schema_version == 1 and .ok == true and (.machines | index(\"hello_fireworks\") != null)",
    );
    let ws_id = cold_deploy["workspace_id"]
        .as_str()
        .expect("workspace_id")
        .to_owned();
    eprintln!(
        "[TB-03 LIVE] cold deploy ok in {:.0} ms: ws={ws_id}, dep={}",
        cold_dur.as_secs_f64() * 1000.0,
        cold_deploy["deployment_id"]
    );

    // Resolve Sprite name from status and attach in-Sprite HTTP relay to local starness-ai-gateway
    let (status_after, _) = run_cli_piped_jq(
        &["cloud", "status", "--json"],
        &cloud_url,
        &pat_token,
        ".schema_version == 1 and .ok == true and (.workspaces | length == 1)",
    );
    let sprite_name = status_after["workspaces"][0]["sprite_name"]
        .as_str()
        .expect("sprite_name")
        .to_owned();
    assert!(
        sprite_name.starts_with("tb03-"),
        "expected tb03- sprite prefix, got {sprite_name}"
    );
    let relay_handles = start_in_sprite_gateway_relay(
        &sprites_api_url,
        &sprite_name,
        &scoped_token,
        gw_port,
        Arc::clone(&stop_relay),
    )
    .await;
    guard.abort_handles.extend(relay_handles);

    // 3. Warm re-deploy (< 400 ms gate on warm reload; measure CLI round-trip)
    fs::write(
        &prompts_file,
        "DEFAULT_PROMPT = \"Verify TB-03 Starness Cloud CLI tracer (rev 2)\"\n",
    )
    .unwrap();
    let (warm_deploy, warm_dur) = run_cli_piped_jq(
        &[
            "cloud",
            "deploy",
            &entry_str,
            "--workspace",
            &ws_id,
            "--json",
        ],
        &cloud_url,
        &pat_token,
        ".schema_version == 1 and .ok == true and .reloaded_in_place == true and .version == 2",
    );
    let warm_redeploy_ms = warm_dur.as_secs_f64() * 1000.0;
    eprintln!(
        "[TB-03 LIVE] warm re-deploy ok in {warm_redeploy_ms:.1} ms: dep={}, v={}",
        warm_deploy["deployment_id"], warm_deploy["version"]
    );
    assert!(
        warm_redeploy_ms < 400.0,
        "expected warm_redeploy_ms < 400.0, got {warm_redeploy_ms:.1} ms"
    );

    // 4. starness cloud run hello_fireworks --input '{}' --wait --json
    let (run_json, run_dur) = run_cli_piped_jq(
        &[
            "cloud",
            "run",
            "hello_fireworks",
            "--workspace",
            &ws_id,
            "--input",
            "{}",
            "--wait",
            "--timeout-ms",
            "60000",
            "--json",
        ],
        &cloud_url,
        &pat_token,
        ".schema_version == 1 and .ok == true and .status == \"completed\" and (.context.reply | length > 0) and (.usage != null)",
    );
    let instance_id = run_json["id"].as_str().expect("instance id").to_owned();
    eprintln!(
        "[TB-03 LIVE] run --wait ok in {:.0} ms: id={instance_id}, reply={:?}, usage={}",
        run_dur.as_secs_f64() * 1000.0,
        run_json["context"]["reply"],
        run_json["usage"]
    );

    // 5. starness cloud logs hello_fireworks <id> --after 0 --limit 20 --json
    let (logs_json, _) = run_cli_piped_jq(
        &[
            "cloud",
            "logs",
            "hello_fireworks",
            &instance_id,
            "--workspace",
            &ws_id,
            "--after",
            "0",
            "--limit",
            "20",
            "--json",
        ],
        &cloud_url,
        &pat_token,
        ".schema_version == 1 and .ok == true and .count > 0 and (.records | length > 0)",
    );
    eprintln!(
        "[TB-03 LIVE] logs ok: count={} records",
        logs_json["count"]
    );

    // 6. Verify Postgres two-phase ledger settlement: debits_pending_ns == 0 && debits_posted_ns > 0
    let ledger_row = run_psql(
        &psql,
        &db_url,
        &format!(
            "SELECT debits_pending_ns, debits_posted_ns FROM wallet_accounts WHERE tenant_id = '{org_id}';"
        ),
    );
    let mut cols = ledger_row.split('|');
    let pending_ns: i64 = cols.next().unwrap_or("999").parse().unwrap();
    let posted_ns: i64 = cols.next().unwrap_or("0").parse().unwrap();
    eprintln!("[TB-03 LIVE] Postgres wallet: debits_pending_ns={pending_ns}, debits_posted_ns={posted_ns}");
    assert_eq!(pending_ns, 0, "expected debits_pending_ns == 0");
    assert!(posted_ns > 0, "expected debits_posted_ns > 0");

    // 7. Delete workspace via Control Plane API and verify 0 tb03-* Sprites remain
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let del_resp = http
        .delete(format!("{cloud_url}/v1/workspaces/{ws_id}"))
        .bearer_auth(&pat_token)
        .send()
        .await
        .expect("DELETE workspace");
    assert!(
        del_resp.status().is_success(),
        "DELETE workspace failed: {}",
        del_resp.status()
    );

    let del_deadline = Instant::now() + Duration::from_secs(10);
    let mut remaining = list_tb03_sprites(&http, &sprites_api_url, &org_token).await;
    while !remaining.is_empty() && Instant::now() < del_deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
        remaining = list_tb03_sprites(&http, &sprites_api_url, &org_token).await;
    }
    assert!(
        remaining.is_empty(),
        "expected 0 tb03-* Sprites after DELETE workspace (10 s poll), found {}: {remaining:?}",
        remaining.len()
    );

    guard.finish().await;

    eprintln!("[TB-03 LIVE] PASS: 0 tb03-* Sprites remain, warm_redeploy_ms={warm_redeploy_ms:.1}");
}
