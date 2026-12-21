use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde_json::Value;

const SPRITE_ORG: &str = "starness";
const DEFAULT_LINUX_BIN_PATH: &str = "/tmp/starness-tb01-linux";

struct SpriteCleanupGuard {
    org: String,
    name: String,
}

impl SpriteCleanupGuard {
    fn new(org: &str, name: String) -> Self {
        assert!(
            name.starts_with("tb01-"),
            "SpriteCleanupGuard refuses non-tb01 sprite `{name}`"
        );
        Self {
            org: org.to_owned(),
            name,
        }
    }

    fn destroy_now(&self) -> anyhow::Result<()> {
        assert!(
            self.name.starts_with("tb01-"),
            "refusing to destroy non-tb01 sprite `{}`",
            self.name
        );
        let out = Command::new("sprite")
            .args(["destroy", "-o", &self.org, "--force", &self.name])
            .output()
            .context("failed invoking `sprite destroy`")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.to_ascii_lowercase().contains("not found") {
                bail!("`sprite destroy {}` failed: {stderr}", self.name);
            }
        }
        Ok(())
    }
}

impl Drop for SpriteCleanupGuard {
    fn drop(&mut self) {
        if self.name.starts_with("tb01-") {
            let _ = Command::new("sprite")
                .args(["destroy", "-o", &self.org, "--force", &self.name])
                .output();
        }
    }
}

struct LocalTempDir(PathBuf);

impl LocalTempDir {
    fn new(prefix: &str) -> anyhow::Result<Self> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "starness-{prefix}-{}-{ts}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for LocalTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn resolve_linux_binary() -> anyhow::Result<PathBuf> {
    let raw = std::env::var("STARNESS_LINUX_BIN_PATH")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_LINUX_BIN_PATH.to_owned());
    let path = PathBuf::from(raw);
    let meta = std::fs::metadata(&path)
        .with_context(|| format!("missing Linux binary at `{}`", path.display()))?;
    if !meta.is_file() || meta.len() < 1024 {
        bail!("invalid Linux binary at `{}`", path.display());
    }
    let header = std::fs::read(&path)?;
    if header.get(..4) != Some(b"\x7fELF") {
        bail!(
            "`{}` is not an ELF Linux binary (set STARNESS_LINUX_BIN_PATH)",
            path.display()
        );
    }
    Ok(path)
}

fn sprite_api_get_json(path: &str) -> anyhow::Result<Value> {
    let out = Command::new("sprite")
        .args(["api", "-o", SPRITE_ORG, path])
        .output()
        .with_context(|| format!("failed running `sprite api {path}`"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!("`sprite api {path}` failed ({}):\nstdout: {stdout}\nstderr: {stderr}", out.status);
    }
    let json_start = stdout
        .find('{')
        .ok_or_else(|| anyhow::anyhow!("no JSON object in `sprite api {path}` output: {stdout}"))?;
    let parsed: Value = serde_json::from_str(&stdout[json_start..])
        .with_context(|| format!("invalid JSON from `sprite api {path}`: {stdout}"))?;
    Ok(parsed)
}

fn sprite_push_file(sprite_name: &str, local: &Path, remote: &str) -> anyhow::Result<()> {
    let size = std::fs::metadata(local)
        .with_context(|| format!("stat `{}`", local.display()))?
        .len();
    if size > 4 * 1024 * 1024 {
        let file = std::fs::File::open(local)
            .with_context(|| format!("open `{}`", local.display()))?;
        let script = format!("mkdir -p \"$(dirname '{remote}')\" && cat > '{remote}'");
        let out = Command::new("sprite")
            .args([
                "exec",
                "-o",
                SPRITE_ORG,
                "-s",
                sprite_name,
                "--no-port-forward",
                "--",
                "bash",
                "-lc",
                &script,
            ])
            .stdin(Stdio::from(file))
            .output()
            .with_context(|| format!("failed streaming `{}` to `{remote}`", local.display()))?;
        if !out.status.success() {
            bail!(
                "`sprite exec` file upload failed ({}):\nstdout: {}\nstderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        return Ok(());
    }
    let out = Command::new("sprite")
        .args([
            "file",
            "push",
            "-o",
            SPRITE_ORG,
            "-s",
            sprite_name,
            "-p",
            local.to_str().expect("utf8 path"),
            remote,
        ])
        .output()
        .with_context(|| format!("failed pushing `{}` to `{remote}`", local.display()))?;
    if !out.status.success() {
        bail!(
            "`sprite file push` failed ({}):\nstdout: {}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

fn sprite_exec_with_mode(
    sprite_name: &str,
    script: &str,
    http_post: bool,
) -> anyhow::Result<String> {
    let mut args = vec!["exec", "-o", SPRITE_ORG, "-s", sprite_name];
    if http_post {
        args.push("--http-post");
    }
    args.extend(["--no-port-forward", "--", "bash", "-lc", script]);
    let out = Command::new("sprite")
        .args(args)
        .output()
        .context("failed invoking `sprite exec`")?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!(
            "`sprite exec` failed ({}):\nscript:\n{script}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );
    }
    Ok(stdout)
}

fn sprite_exec_post(sprite_name: &str, script: &str) -> anyhow::Result<String> {
    sprite_exec_with_mode(sprite_name, script, true)
}

fn sprite_exec(sprite_name: &str, script: &str) -> anyhow::Result<String> {
    sprite_exec_with_mode(sprite_name, script, false)
}

#[tokio::test]
#[ignore = "requires live sprite CLI auth on org starness"]
async fn live_sprite_keep_awake_survives_65s_zero_socket_cutoff_and_hot_reloads()
-> anyhow::Result<()> {
    let linux_bin = resolve_linux_binary()?;
    let suffix = format!(
        "{:x}",
        (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            & 0xffff_ffff)
    );
    let sprite_name = format!("tb01-verify-{suffix}");
    assert!(sprite_name.starts_with("tb01-"));

    let create_out = Command::new("sprite")
        .args(["create", "-o", SPRITE_ORG, "--skip-console", &sprite_name])
        .output()
        .context("failed invoking `sprite create`")?;
    if !create_out.status.success() {
        bail!(
            "`sprite create {sprite_name}` failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&create_out.stdout),
            String::from_utf8_lossy(&create_out.stderr)
        );
    }
    let guard = SpriteCleanupGuard::new(SPRITE_ORG, sprite_name.clone());
    println!("[live-sprite] created Sprite `{sprite_name}` in org `{SPRITE_ORG}`");

    let local_dir = LocalTempDir::new("live-sprite")?;
    let tracer_v1 = local_dir.path().join("tracer.star");
    std::fs::write(
        &tracer_v1,
        r#"
load("@starness/exec", "exec_result", "invoke_cmd")
load("@starness/llm", "invoke_llm", "llm_text")

Ctx = record(
    ticks = field(int, 0),
    elapsed_sec = field(int, 0),
    llm_reply = field(str, ""),
)
S = state_space("idle", "running_65s", "calling_llm", "done", "failed")

def parse_exec_ticks(ctx: Ctx, ev: dict) -> Ctx:
    res = exec_result(ev)
    lines = [line for line in res.stdout.strip().splitlines() if line]
    first = int(lines[0])
    last = int(lines[-1])
    return update(ctx, ticks = len(lines), elapsed_sec = last - first)

chart = statechart(
    id = "tb01_tracer",
    initial = S.idle,
    context = Ctx(),
    states = {
        S.idle: state(
            on = [transition(event = "START", target = S.running_65s)],
        ),
        S.running_65s: state(
            invoke = invoke_cmd(
                cmd = ["bash", "-c", "date +%s; for i in $(seq 1 13); do sleep 5; date +%s; done"],
                timeout_ms = 120000,
                on_done = outcome(target = S.calling_llm, assign = parse_exec_ticks),
                on_error = S.failed,
            ),
        ),
        S.calling_llm: state(
            invoke = invoke_llm(
                model = "fireworks-ai/deepseek-v4p1-flash-1214",
                prompt = "verify sprite gateway",
                stream = False,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, llm_reply = llm_text(ev)),
                ),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#,
    )?;

    let mock_gw = local_dir.path().join("mock_gateway.py");
    std::fs::write(
        &mock_gw,
        r#"import json
from http.server import BaseHTTPRequestHandler, HTTPServer

class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length).decode("utf-8")
        record = {
            "path": self.path,
            "headers": {k.lower(): v for k, v in self.headers.items()},
            "body": json.loads(raw) if raw else {},
        }
        with open("/home/sprite/tb01/gateway_req.json", "w") as f:
            json.dump(record, f)
        resp = json.dumps({
            "id": "chatcmpl-sprite-1",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "accounts/fireworks/models/deepseek-v4p1-flash-1214",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "sprite-gateway-ok"},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16},
        }).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(resp)))
        self.end_headers()
        self.wfile.write(resp)

    def log_message(self, fmt, *args):
        return

HTTPServer(("127.0.0.1", 19090), Handler).serve_forever()
"#,
    )?;

    let trigger_py = local_dir.path().join("trigger_chunked.py");
    std::fs::write(
        &trigger_py,
        r#"import http.client, json, os, socket, time

tok = os.environ["SERVE_TOK"]
raw = (
    "POST /machines/tb01_tracer/instances HTTP/1.1\r\n"
    "Host: 127.0.0.1:8080\r\n"
    f"Authorization: Bearer {tok}\r\n"
    "Content-Type: application/json\r\n"
    "Transfer-Encoding: chunked\r\n"
    "Connection: close\r\n\r\n"
    "13\r\n"
    "{\"id\":\"run-live-1\"}\r\n"
    "0\r\n\r\n"
).encode("utf-8")
with socket.create_connection(("127.0.0.1", 8080), timeout=5) as s:
    s.sendall(raw)
    create_resp = b""
    while True:
        chunk = s.recv(4096)
        if not chunk:
            break
        create_resp += chunk
assert create_resp.startswith(b"HTTP/1.1 201 "), create_resp.decode("utf-8", "replace")

conn = http.client.HTTPConnection("127.0.0.1", 8080, timeout=5)
conn.request("POST", "/machines/tb01_tracer/instances/run-live-1/events/START", headers={"Authorization": f"Bearer {tok}"})
ev_res = conn.getresponse()
assert ev_res.status == 200, ev_res.read()
ev_res.read()

for _ in range(25):
    conn.request("GET", "/health", headers={"Authorization": f"Bearer {tok}"})
    h_res = conn.getresponse()
    health = json.loads(h_res.read().decode("utf-8"))
    if health.get("in_flight_invokes", 0) >= 1:
        print(json.dumps(health))
        conn.close()
        raise SystemExit(0)
    time.sleep(0.1)
raise SystemExit("in_flight_invokes never reached 1")
"#,
    )?;

    sprite_exec_post(
        &sprite_name,
        "mkdir -p /home/sprite/tb01/workflows /home/sprite/bin",
    )?;
    sprite_push_file(&sprite_name, &linux_bin, "/home/sprite/bin/starness")?;
    sprite_push_file(
        &sprite_name,
        &tracer_v1,
        "/home/sprite/tb01/workflows/tracer.star",
    )?;
    sprite_push_file(
        &sprite_name,
        &mock_gw,
        "/home/sprite/tb01/mock_gateway.py",
    )?;
    sprite_push_file(
        &sprite_name,
        &trigger_py,
        "/home/sprite/tb01/trigger_chunked.py",
    )?;

    let serve_tok = "tb01_live_serve_token";
    let gw_tok = "st_sp_live_secret_token_999";

    let start_out = sprite_exec_post(
        &sprite_name,
        &format!(
            "chmod +x /home/sprite/bin/starness && \
             nohup python3 /home/sprite/tb01/mock_gateway.py >/home/sprite/tb01/gw.log 2>&1 </dev/null & \
             STARNESS_SERVE_TOKEN={serve_tok} \
             STARNESS_AI_GATEWAY_URL=http://127.0.0.1:19090 \
             STARNESS_AI_GATEWAY_TOKEN={gw_tok} \
             nohup /home/sprite/bin/starness serve /home/sprite/tb01/workflows \
               --bind 127.0.0.1:8080 \
               --db /home/sprite/tb01/state.db \
               >/home/sprite/tb01/serve.log 2>&1 </dev/null & \
             for i in $(seq 1 50); do \
               if curl -sf http://127.0.0.1:8080/health >/dev/null; then break; fi; \
               sleep 0.1; \
             done && \
             SERVE_TOK={serve_tok} python3 /home/sprite/tb01/trigger_chunked.py"
        ),
    )?;
    let initial_health: Value = serde_json::from_str(start_out.trim())
        .with_context(|| format!("parse initial /health output: {start_out}"))?;
    assert_eq!(initial_health["in_flight_invokes"], 1);
    assert!(initial_health["disk_used_bytes"].as_u64().unwrap_or(0) > 0);
    println!("[live-sprite] started 65s invoke with all client sockets closed: {initial_health}");

    let zero_socket_start = Instant::now();
    tokio::time::sleep(Duration::from_secs(40)).await;
    let t_mid = zero_socket_start.elapsed().as_secs_f64();
    let sprite_mid = sprite_api_get_json(&format!("/v1/sprites/{sprite_name}"))?;
    let ka_mid = sprite_api_get_json(&format!("/v1/sprites/{sprite_name}/keep-awake"))?;
    println!(
        "[live-sprite] t={t_mid:.1}s status={} keep_awake={ka_mid}",
        sprite_mid["status"]
    );
    assert_eq!(
        sprite_mid["status"], "running",
        "Sprite suspended past 30s cutoff despite active invoke: {sprite_mid}"
    );
    assert!(
        ka_mid["keep_awake_until_ms"].is_u64(),
        "expected active keep_awake_until_ms lease at t={t_mid:.1}s, got: {ka_mid}"
    );

    let remaining_wait = Duration::from_secs(72).saturating_sub(zero_socket_start.elapsed());
    tokio::time::sleep(remaining_wait).await;

    let mut cleared_ka = None;
    for _ in 0..10 {
        let ka_after = sprite_api_get_json(&format!("/v1/sprites/{sprite_name}/keep-awake"))?;
        if ka_after["keep_awake_until_ms"].is_null() {
            cleared_ka = Some(ka_after);
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let ka_final = cleared_ka.ok_or_else(|| {
        anyhow::anyhow!("expected keep_awake_until_ms == null after 65s invoke completed")
    })?;
    println!(
        "[live-sprite] t={:.1}s keep_awake cleared: {ka_final}",
        zero_socket_start.elapsed().as_secs_f64()
    );

    let snap_raw = sprite_exec(
        &sprite_name,
        &format!(
            "curl -sf -H 'Authorization: Bearer {serve_tok}' \
             http://127.0.0.1:8080/machines/tb01_tracer/instances/run-live-1"
        ),
    )?;
    let snap: Value = serde_json::from_str(snap_raw.trim())?;
    assert_eq!(snap["status"], "completed", "instance snapshot: {snap}");
    assert_eq!(snap["context"]["ticks"], 14);
    assert!(
        snap["context"]["elapsed_sec"].as_i64().unwrap_or(0) >= 64,
        "expected >= 64s elapsed across 14 ticks, got: {snap}"
    );
    assert_eq!(snap["context"]["llm_reply"], "sprite-gateway-ok");

    let gw_captured_raw = sprite_exec(&sprite_name, "cat /home/sprite/tb01/gateway_req.json")?;
    let gw_captured: Value = serde_json::from_str(gw_captured_raw.trim())?;
    assert_eq!(gw_captured["path"], "/llm/fireworks-ai/chat/completions");
    assert_eq!(
        gw_captured["headers"]["x-starness-machine"],
        "tb01_tracer"
    );
    assert_eq!(gw_captured["headers"]["x-starness-run-id"], "run-live-1");
    assert_eq!(
        gw_captured["headers"]["x-starness-state"],
        "calling_llm"
    );
    assert!(gw_captured["body"].get("max_tokens").is_none());

    let trace_jsonl = sprite_exec(
        &sprite_name,
        &format!(
            "curl -sf -H 'Authorization: Bearer {serve_tok}' \
             'http://127.0.0.1:8080/machines/tb01_tracer/instances/run-live-1/trace?format=jsonl'"
        ),
    )?;
    assert!(
        !trace_jsonl.contains(gw_tok),
        "gateway bearer token leaked into JSONL trace"
    );

    let tracer_v2 = local_dir.path().join("tracer_v2.star");
    std::fs::write(
        &tracer_v2,
        r#"
S = state_space("reloaded_v2", "done")
chart = statechart(
    id = "tb01_tracer",
    initial = S.reloaded_v2,
    states = {
        S.reloaded_v2: state(on = [transition(event = "FINISH", target = S.done)]),
        S.done: final_state(),
    },
)
"#,
    )?;
    let extra_v2 = local_dir.path().join("extra_v2.star");
    std::fs::write(
        &extra_v2,
        r#"
S = state_space("ready")
chart = statechart(id = "tb01_extra_v2", initial = S.ready, states = {S.ready: state()})
"#,
    )?;
    sprite_push_file(
        &sprite_name,
        &tracer_v2,
        "/home/sprite/tb01/workflows/tracer.star",
    )?;
    sprite_push_file(
        &sprite_name,
        &extra_v2,
        "/home/sprite/tb01/workflows/extra_v2.star",
    )?;

    let reload_raw = sprite_exec(
        &sprite_name,
        &format!(
            "curl -sf -X POST -H 'Authorization: Bearer {serve_tok}' http://127.0.0.1:8080/reload"
        ),
    )?;
    let reload_json: Value = serde_json::from_str(reload_raw.trim())?;
    assert_eq!(reload_json["ok"], true);
    let machines = reload_json["machines"]
        .as_array()
        .context("reload machines array")?;
    assert!(machines.iter().any(|m| m == "tb01_tracer"));
    assert!(machines.iter().any(|m| m == "tb01_extra_v2"));
    println!("[live-sprite] POST /reload succeeded: {reload_json}");

    let preserved_raw = sprite_exec(
        &sprite_name,
        &format!(
            "curl -sf -H 'Authorization: Bearer {serve_tok}' \
             http://127.0.0.1:8080/machines/tb01_tracer/instances/run-live-1"
        ),
    )?;
    let preserved: Value = serde_json::from_str(preserved_raw.trim())?;
    assert_eq!(preserved["status"], "completed");

    guard.destroy_now()?;
    println!("[live-sprite] destroyed Sprite `{sprite_name}` cleanly");
    Ok(())
}
