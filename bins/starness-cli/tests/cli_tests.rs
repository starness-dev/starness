use std::path::PathBuf;
use std::process::Command;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_starness")
}

fn workspace_file(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel)
}

#[test]
fn check_order_workflow_exits_zero() {
    let output = Command::new(bin_path())
        .arg("check")
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .output()
        .expect("run starness check");

    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("OK"));
    assert!(stdout.contains("order_workflow"));
}

#[test]
fn check_broken_star_file_exits_nonzero_with_diagnostics() {
    let tmp_path = std::env::temp_dir().join("starness_broken_test.star");
    std::fs::write(
        &tmp_path,
        r#"
idle = state_id("idle")
chart = machine(
    id = "broken",
    initial = idle,
    states = {
        idle: state(
            on = [transition(event = "GO", target = "raw_string_not_allowed")],
        ),
    },
)
"#,
    )
    .expect("write broken star file");

    let output = Command::new(bin_path())
        .arg("check")
        .arg(&tmp_path)
        .output()
        .expect("run starness check on broken file");

    let _ = std::fs::remove_file(&tmp_path);

    assert!(!output.status.success(), "broken file must exit non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("static typecheck failed"),
        "expected diagnostic on stderr, got:\n{stderr}"
    );
}

#[test]
fn diagram_outputs_mermaid_state_diagram_v2() {
    let output = Command::new(bin_path())
        .arg("diagram")
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .output()
        .expect("run starness diagram");

    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("stateDiagram-v2"),
        "expected Mermaid stateDiagram-v2 header, got:\n{stdout}"
    );
    assert!(stdout.contains("validating"));
    assert!(stdout.contains("charging"));
}

#[test]
fn run_executes_order_workflow_events_end_to_end() {
    let output = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .arg("--event")
        .arg(r#"{"type":"APPROVED","amount":250}"#)
        .arg("--event")
        .arg("CHARGE_OK")
        .output()
        .expect("run starness run");

    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("action `CHARGE_CARD` invoked"));
    assert!(stdout.contains("action `NOTIFY_USER` invoked"));
    assert!(stdout.contains("done=true"));
}

#[test]
fn check_builtin_http_and_acp_examples_exits_zero() {
    let output = Command::new(bin_path())
        .arg("check")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/checkout_http.star"))
        .arg(workspace_file("bins/starness-cli/tests/fixtures/ci_autofix_acp.star"))
        .arg(workspace_file("bins/starness-cli/tests/fixtures/deployment_pipeline.star"))
        .arg(workspace_file("bins/starness-cli/tests/fixtures/multi_agent_acp.star"))
        .output()
        .expect("run starness check on zero-compile examples");

    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("checkout_http"));
    assert!(stdout.contains("multi_agent_acp"));
}

#[test]
fn parent_workflow_invokes_child_starness_over_stdio_acp_protocol() {
    let tmp_dir = std::env::temp_dir();
    let child_path = tmp_dir.join("starness_child_acp_agent.star");
    let parent_path = tmp_dir.join("starness_parent_acp_caller.star");

    // Child statechart served via `starness acp <child_path>`:
    // Receives prompt in `ctx.task`, runs a shell transform via `@starness/exec`, and finishes!
    std::fs::write(
        &child_path,
        r#"
load("@starness/exec", "ExecSpec", "exec_spec", "invoke_cmd")

ChildCtx = record(task = str, result = str)
S = state_space("working", "done")

def build_cmd(ctx: ChildCtx) -> ExecSpec:
    return exec_spec(cmd = ["sh", "-c", "printf 'PLAN_FOR:'\"$TASK\"", ], env = {"TASK": ctx.task})

def save_res(ctx: ChildCtx, event: dict) -> ChildCtx:
    return ChildCtx(task = ctx.task, result = event["output"]["stdout"])

chart = machine(
    id = "child_planner_agent",
    initial = S.working,
    context = ChildCtx(task = "", result = ""),
    states = {
        S.working: state(
            invoke = invoke_cmd(
                cmd = build_cmd,
                on_done = outcome(target = S.done, assign = save_res),
            ),
        ),
        S.done: final_state(),
    },
)
"#,
    )
    .expect("write child acp star file");

    // Parent statechart executed via `starness run <parent_path>`:
    // Uses `@starness/acp` to spawn `starness acp <child_path>` over stdio JSON-RPC!
    let parent_src = format!(
        r#"
load("@starness/acp", "acp_agent", "invoke_agent")

ParentCtx = record(goal = str, agent_reply = str)
S = state_space("delegating", "completed", "failed")

sub_agent = acp_agent(
    id = "sub_planner",
    command = {bin:?},
    args = ["acp", {child:?}],
)

def make_prompt(ctx: ParentCtx) -> str:
    return ctx.goal

def capture_reply(ctx: ParentCtx, event: dict) -> ParentCtx:
    return ParentCtx(goal = ctx.goal, agent_reply = event["output"]["text"])

chart = machine(
    id = "parent_orchestrator",
    initial = S.delegating,
    context = ParentCtx(goal = "oauth2-flow", agent_reply = ""),
    states = {{
        S.delegating: state(
            invoke = invoke_agent(
                agent = sub_agent,
                prompt = make_prompt,
                on_done = outcome(target = S.completed, assign = capture_reply),
                on_error = S.failed,
            ),
        ),
        S.completed: final_state(output = {{"ok": True}}),
        S.failed: final_state(output = {{"ok": False}}),
    }},
)
"#,
        bin = bin_path(),
        child = child_path.to_string_lossy()
    );
    std::fs::write(&parent_path, parent_src).expect("write parent acp star file");

    let output = Command::new(bin_path())
        .arg("run")
        .arg(&parent_path)
        .output()
        .expect("run parent starness invoking child acp agent");

    let _ = std::fs::remove_file(&child_path);
    let _ = std::fs::remove_file(&parent_path);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "parent workflow failed!\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("PLAN_FOR:oauth2-flow"),
        "expected child ACP agent output in parent context, got:\n{stdout}"
    );
    assert!(stdout.contains(r#"active=["completed"]"#));
}


fn parse_jsonl(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSONL line {l:?}: {e}")))
        .collect()
}

#[test]
fn run_trace_to_stdout_emits_only_jsonl_and_moves_human_output_to_stderr() {
    let output = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .arg("--trace")
        .arg("-")
        .arg("--event")
        .arg(r#"{"type":"APPROVED","amount":250}"#)
        .arg("--event")
        .arg("CHARGE_OK")
        .output()
        .expect("run starness run --trace -");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr:\n{stderr}");

    let records = parse_jsonl(&stdout);
    let kinds: Vec<&str> = records.iter().map(|r| r["kind"].as_str().unwrap_or("")).collect();
    assert_eq!(kinds, vec!["started", "transition", "transition"], "{stdout}");
    for (i, r) in records.iter().enumerate() {
        assert_eq!(r["seq"], serde_json::json!(i + 1));
        assert_eq!(r["machine"], serde_json::json!("order_workflow"));
    }
    assert_eq!(records[2]["to"], serde_json::json!(["fulfilled"]));

    // Human-readable progress is still available, on stderr.
    assert!(stderr.contains("[init] machine=`order_workflow`"), "{stderr}");
    assert!(stderr.contains("action `NOTIFY_USER` invoked"), "{stderr}");
}

#[test]
fn run_trace_to_file_captures_service_progress_from_async_builtins() {
    let dir = std::env::temp_dir().join(format!(
        "starness_trace_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let chart_path = dir.join("build.star");
    let trace_path = dir.join("trace.jsonl");
    std::fs::write(
        &chart_path,
        r#"
load("@starness/exec", "invoke_cmd")

S = state_space("building", "ok", "failed")

chart = machine(
    id = "build",
    initial = S.building,
    states = {
        S.building: state(
            invoke = invoke_cmd(
                id = "compile",
                cmd = ["sh", "-c", "echo compiling; echo warning: unused >&2; echo finished"],
                on_done = S.ok,
                on_error = S.failed,
            ),
        ),
        S.ok: final_state(),
        S.failed: final_state(),
    },
)
"#,
    )
    .expect("write chart");

    let output = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--trace")
        .arg(&trace_path)
        .output()
        .expect("run starness run --trace <file>");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("[done] machine=`build`"), "human output stays on stdout: {stdout}");

    let trace = std::fs::read_to_string(&trace_path).expect("trace file");
    let _ = std::fs::remove_dir_all(&dir);
    let records = parse_jsonl(&trace);

    let progress: Vec<(String, String)> = records
        .iter()
        .filter(|r| r["kind"] == "service_progress")
        .map(|r| {
            assert_eq!(r["invoke_id"], "compile");
            assert_eq!(r["state"], "building");
            (
                r["stream"].as_str().unwrap_or("").to_owned(),
                r["chunk"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert!(progress.contains(&("stdout".into(), "compiling".into())), "{trace}");
    assert!(progress.contains(&("stdout".into(), "finished".into())), "{trace}");
    assert!(progress.contains(&("stderr".into(), "warning: unused".into())), "{trace}");

    let kinds: Vec<&str> = records.iter().map(|r| r["kind"].as_str().unwrap_or("")).collect();
    assert_eq!(kinds.first(), Some(&"started"));
    assert!(kinds.contains(&"service_started"));
    assert!(kinds.contains(&"service_finished"));
    assert_eq!(kinds.last(), Some(&"stopped"), "{trace}");
}

#[test]
fn run_acp_turn_uses_native_starness_mcp_bridge_and_streams_artifact_traces() {
    let dir = std::env::temp_dir().join(format!(
        "starness_cli_mcp_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let agent_py = dir.join("mock_agent.py");
    let chart_path = dir.join("workflow.star");

    std::fs::write(
        &agent_py,
        r#"import json, os, subprocess, sys

def send_acp(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def mcp_rpc(proc, req_id, method, params=None):
    msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
    if params is not None:
        msg["params"] = params
    proc.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
    proc.stdin.flush()
    return json.loads(proc.stdout.readline().decode("utf-8"))

mcp_proc = None
for raw in sys.stdin:
    req = json.loads(raw)
    m, rid = req.get("method"), req.get("id")
    if m == "initialize":
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif m == "session/new":
        srv = req["params"]["mcpServers"][0]
        # Verify the CLI passed its own native `starness mcp-bridge` binary!
        assert os.path.basename(srv["command"]).startswith("starness"), f"expected native starness binary, got {srv}"
        assert srv["args"][0] == "mcp-bridge", f"unexpected args: {srv}"
        assert "--token" not in srv["args"], f"token leaked into args: {srv}"
        bridge_env = os.environ.copy()
        for entry in srv.get("env", []):
            bridge_env[entry["name"]] = entry["value"]
        assert "STARNESS_MCP_BRIDGE_TOKEN" in bridge_env, f"missing bridge token env: {srv}"
        mcp_proc = subprocess.Popen([srv["command"]] + srv["args"], env=bridge_env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        mcp_rpc(mcp_proc, 1, "initialize", {"protocolVersion": "2024-11-05"})
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "cli-sess-1"}})
    elif m == "session/prompt":
        res = mcp_rpc(mcp_proc, 2, "tools/call", {
            "name": "submit_plan",
            "arguments": {"summary": "Native bridge plan", "steps": ["step A", "step B"]}
        })
        assert res["result"]["isError"] is False, res
        mcp_proc.stdin.close()
        mcp_proc.wait(timeout=5)
        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        break
"#,
    )
    .expect("write mock_agent.py");

    let chart_src = format!(
        r#"
load("@starness/acp", "acp_agent", "artifact_tool", "invoke_agent")

Ctx = record(summary = str)
Plan = record(summary = str, steps = list[str])

def save_plan(ctx: Ctx, event: dict) -> Ctx:
    plan = event["output"]["artifacts"]["submit_plan"]
    return Ctx(summary = plan["summary"])

planner = acp_agent(
    id = "planner",
    command = "python3",
    args = ["-u", {agent_path}],
)

S = state_space("planning", "done", "failed")

chart = machine(
    id = "cli_mcp_workflow",
    initial = S.planning,
    context = Ctx(summary = ""),
    states = {{
        S.planning: state(
            invoke = invoke_agent(
                agent = planner,
                prompt = "Make plan",
                tools = [
                    artifact_tool("submit_plan", schema = Plan, description = "Submit plan"),
                ],
                on_done = outcome(target = S.done, assign = save_plan),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    }},
)
"#,
        agent_path = serde_json::to_string(&agent_py.to_string_lossy()).unwrap(),
    );
    std::fs::write(&chart_path, chart_src).expect("write workflow.star");

    let output = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--trace")
        .arg("-")
        .output()
        .expect("run starness run --trace -");

    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let records = parse_jsonl(&stdout);
    let artifact_progress = records
        .iter()
        .find(|r| r["kind"] == "service_progress" && r["stream"] == "artifact")
        .expect("expected `artifact` service_progress record in JSONL trace");
    let chunk: serde_json::Value =
        serde_json::from_str(artifact_progress["chunk"].as_str().unwrap()).unwrap();
    assert_eq!(chunk["tool"], "submit_plan");
    assert_eq!(chunk["artifact"]["summary"], "Native bridge plan");

    let final_transition = records
        .iter()
        .rfind(|r| r["kind"] == "transition")
        .expect("final transition");
    assert_eq!(final_transition["to"], serde_json::json!(["done"]));
    assert_eq!(
        final_transition["context"]["summary"],
        serde_json::json!("Native bridge plan")
    );
}

fn spawn_mock_deploy_control_api() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock deploy API");
    let port = listener.local_addr().unwrap().port();
    let incidents = Arc::new(AtomicUsize::new(0));
    let incidents_clone = Arc::clone(&incidents);

    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            let body = if first_line.contains("/v1/deploy-window") {
                r#"{"freeze":false}"#
            } else if first_line.contains("/v1/canary-metrics") {
                r#"{"error_rate":0.001}"#
            } else if first_line.contains("/v1/incidents") {
                incidents_clone.fetch_add(1, Ordering::SeqCst);
                r#"{"paged":true}"#
            } else {
                r#"{}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (port, incidents)
}

#[test]
fn run_events_stdin_drives_deployment_pipeline_standalone_without_control_api() {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/deployment_pipeline.star"))
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .arg("--context")
        .arg(r#"{"bake_interval_ms": 20}"#)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn standalone deployment_pipeline");

    {
        let mut stdin = child.stdin.take().expect("stdin");
        writeln!(stdin, r#"{{"type":"APPROVE","by":"alice"}}"#).unwrap();
        writeln!(stdin, r#"{{"type":"APPROVE","by":"joe"}}"#).unwrap();
        writeln!(stdin, "START_ROLLOUT").unwrap();
    }

    let output = child.wait_with_output().expect("wait standalone deployment_pipeline");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let records = parse_jsonl(&stdout);
    let final_transition = records
        .iter()
        .rfind(|r| r["kind"] == "transition")
        .expect("final transition");
    assert_eq!(final_transition["to"], serde_json::json!(["live"]), "trace:\n{stdout}");
    assert_eq!(final_transition["output"], serde_json::json!({"status": "live"}));
    assert_eq!(final_transition["context"]["bake_checks"], 2);
    assert_eq!(
        final_transition["context"]["approved_by"],
        serde_json::json!(["alice", "joe"])
    );
}

#[test]
fn run_events_stdin_drives_deployment_pipeline_with_pause_resume_to_live() {
    use std::io::Write;
    use std::process::Stdio;

    let (port, incidents) = spawn_mock_deploy_control_api();
    let ctx_patch = serde_json::json!({
        "control_api": format!("http://127.0.0.1:{port}"),
        "bake_interval_ms": 40,
    })
    .to_string();

    let mut child = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/deployment_pipeline.star"))
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .arg("--context")
        .arg(&ctx_patch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn starness run --events-stdin");

    {
        let mut stdin = child.stdin.take().expect("stdin");
        writeln!(stdin, "# Approve rollout quorum from two engineers").unwrap();
        writeln!(stdin, r#"{{"type":"APPROVE","by":"alice"}}"#).unwrap();
        writeln!(stdin, r#"{{"type":"APPROVE","by":"bob"}}"#).unwrap();
        writeln!(stdin, "START_ROLLOUT").unwrap();
        writeln!(stdin, "sleep:25").unwrap();
        writeln!(stdin, "PAUSE").unwrap();
        writeln!(stdin, "sleep:20").unwrap();
        writeln!(stdin, "RESUME").unwrap();
    }

    let output = child.wait_with_output().expect("wait deployment_pipeline");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let records = parse_jsonl(&stdout);
    let final_transition = records
        .iter()
        .rfind(|r| r["kind"] == "transition")
        .expect("final transition");
    assert_eq!(final_transition["to"], serde_json::json!(["live"]), "trace:\n{stdout}");
    assert_eq!(final_transition["output"], serde_json::json!({"status": "live"}));
    assert_eq!(
        final_transition["context"]["approved_by"],
        serde_json::json!(["alice", "bob"])
    );
    assert_eq!(incidents.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn run_events_stdin_handles_live_rollback_signal_and_pages_oncall() {
    use std::io::Write;
    use std::process::Stdio;

    let (port, incidents) = spawn_mock_deploy_control_api();
    let ctx_patch = serde_json::json!({
        "control_api": format!("http://127.0.0.1:{port}"),
        "bake_interval_ms": 500,
    })
    .to_string();

    let mut child = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/deployment_pipeline.star"))
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .arg("--context")
        .arg(&ctx_patch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn starness run --events-stdin");

    {
        let mut stdin = child.stdin.take().expect("stdin");
        writeln!(stdin, r#"{{"type":"APPROVE","by":"alice"}}"#).unwrap();
        writeln!(stdin, r#"{{"type":"APPROVE","by":"bob"}}"#).unwrap();
        writeln!(stdin, "START_ROLLOUT").unwrap();
        // Wait until rollout enters `bake_wait`, then send emergency `ROLLBACK`!
        writeln!(stdin, "sleep:80").unwrap();
        writeln!(stdin, r#"{{"type":"ROLLBACK","reason":"sev1_p99_spike"}}"#).unwrap();
    }

    let output = child.wait_with_output().expect("wait rollback");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let records = parse_jsonl(&stdout);
    let final_transition = records
        .iter()
        .rfind(|r| r["kind"] == "transition")
        .expect("final transition");
    assert_eq!(
        final_transition["to"],
        serde_json::json!(["rolled_back"]),
        "trace:\n{stdout}"
    );
    assert_eq!(
        final_transition["context"]["reason"],
        serde_json::json!("sev1_p99_spike")
    );
    assert_eq!(incidents.load(std::sync::atomic::Ordering::SeqCst), 1);
}

fn http_call(addr: &str, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let mut stream = TcpStream::connect(addr).expect("connect to starness serve");
    let payload = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).expect("write http request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read http response");
    let (head, resp_body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("missing http header separator for `{method} {path}`, raw={raw:?}"));
    let status_code: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    (status_code, resp_body.to_owned())
}

fn read_bound_addr(stdout: &mut std::io::BufReader<std::process::ChildStdout>) -> String {
    use std::io::BufRead;

    let mut line = String::new();
    stdout.read_line(&mut line).expect("read listening banner");
    let idx = line
        .find("http://")
        .unwrap_or_else(|| panic!("expected `http://` in serve banner, got: {line:?}"));
    line[idx + "http://".len()..].trim().to_owned()
}

#[test]
fn serve_multi_machine_instances_in_memory_sqlite_sse_and_non_completable_actors() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::process::Stdio;

    // Create a temporary non-completable `.star` definition (zero top-level `final_state`s)
    // to host alongside `examples/` on the same server & port.
    let tmp_dir = std::env::temp_dir().join(format!(
        "starness_serve_multi_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let flag_star = tmp_dir.join("feature_flag.star");
    std::fs::write(
        &flag_star,
        r#"
FlagCtx = record(flips = field(int, 0))
S = state_space("disabled", "enabled")

chart: StateMachine = machine(
    id = "feature_flag",
    description = "Long-lived non-completable toggle actor",
    initial = S.disabled,
    context = FlagCtx(),
    states = {
        S.disabled: state(
            on = [
                transition(
                    event = "TOGGLE",
                    target = S.enabled,
                    assign = lambda ctx, _ev: update(ctx, flips = ctx.flips + 1),
                ),
            ],
        ),
        S.enabled: state(
            on = [
                transition(
                    event = "TOGGLE",
                    target = S.disabled,
                    assign = lambda ctx, _ev: update(ctx, flips = ctx.flips + 1),
                ),
            ],
        ),
    },
)
"#,
    )
    .unwrap();

    // Default `--db` is `:memory:`. Pass both `examples/` directory and `feature_flag.star`!
    let mut child = Command::new(bin_path())
        .arg("serve")
        .arg(workspace_file("bins/starness-cli/tests/fixtures"))
        .arg(&flag_star)
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--allow-purge")
        .env("OPENAI_API_KEY", "sk-test-upload")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn multi-machine starness serve");

    let mut stdout_reader = BufReader::new(child.stdout.take().expect("stdout"));
    let addr = read_bound_addr(&mut stdout_reader);

    // 1. Check GET /health and GET /machines catalog (`completable: true` vs `false`)
    let (code, health_body) = http_call(&addr, "GET", "/health", None);
    assert_eq!(code, 200);
    let health: serde_json::Value = serde_json::from_str(&health_body).unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["db"], ":memory:");
    assert_eq!(health["live_instances"], 0);

    let (code, machines_body) = http_call(&addr, "GET", "/machines", None);
    assert_eq!(code, 200);
    let machines: serde_json::Value = serde_json::from_str(&machines_body).unwrap();
    let list = machines["machines"].as_array().unwrap();
    let deploy_meta = list
        .iter()
        .find(|m| m["id"] == "deployment_pipeline")
        .expect("deployment_pipeline registered");
    assert_eq!(deploy_meta["completable"], true);
    let flag_meta = list
        .iter()
        .find(|m| m["id"] == "feature_flag")
        .expect("feature_flag registered");
    assert_eq!(flag_meta["completable"], false);

    let (code, diagram) = http_call(&addr, "GET", "/machines/deployment_pipeline/diagram", None);
    assert_eq!(code, 200);
    assert!(diagram.starts_with("stateDiagram-v2"));

    // 2. Spawn two independent `deployment_pipeline` instances with caller-supplied IDs
    let (code, inst1_body) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances",
        Some(r#"{"id":"payments-v1","context":{"bake_interval_ms":25}}"#),
    );
    assert_eq!(code, 201, "body={inst1_body}");
    let inst1: serde_json::Value = serde_json::from_str(&inst1_body).unwrap();
    assert_eq!(inst1["id"], "payments-v1");
    assert_eq!(inst1["status"], "waiting");

    // Duplicate ID returns 409 Conflict by default, or 200 OK with `?idempotent=true`
    let (code, _) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances",
        Some(r#"{"id":"payments-v1"}"#),
    );
    assert_eq!(code, 409);
    let (code, idem_body) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances?idempotent=true",
        Some(r#"{"id":"payments-v1"}"#),
    );
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&idem_body).unwrap()["id"],
        "payments-v1"
    );

    let (code, _) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances",
        Some(r#"{"id":"auth-v2","context":{"service":"auth-api"}}"#),
    );
    assert_eq!(code, 201);

    // 3. Stream SSE trace on `payments-v1` while driving it to `live`
    let sse_addr = addr.clone();
    let sse_handle = std::thread::spawn(move || {
        let mut s = TcpStream::connect(&sse_addr).expect("connect SSE");
        write!(
            s,
            "GET /machines/deployment_pipeline/instances/payments-v1/trace HTTP/1.1\r\nHost: {sse_addr}\r\nAccept: text/event-stream\r\n\r\n"
        )
        .unwrap();
        let reader = BufReader::new(s);
        let mut data_lines = Vec::new();
        for line in reader.lines().map_while(Result::ok) {
            if let Some(rest) = line.strip_prefix("data: ") {
                data_lines.push(rest.to_owned());
            }
        }
        data_lines
    });

    let (code, _) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances/payments-v1/events",
        Some(r#"{"type":"APPROVE","by":"alice"}"#),
    );
    assert_eq!(code, 200);
    let (code, _) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances/payments-v1/events/APPROVE",
        Some(r#"{"by":"bob"}"#),
    );
    assert_eq!(code, 200);
    let (code, _) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances/payments-v1/events/START_ROLLOUT",
        None,
    );
    assert_eq!(code, 200);

    // SSE stream closes automatically once `payments-v1` reaches `completed` and flushes trace!
    let sse_events = sse_handle.join().expect("join SSE");
    assert!(
        sse_events
            .iter()
            .any(|l| l.contains(r#""kind":"started""#) && l.contains(r#""instance_id":"payments-v1""#)),
        "expected started trace for payments-v1: {sse_events:?}"
    );
    assert!(
        sse_events.iter().any(|l| l.contains(r#""to":["live"]"#)),
        "expected transition to live: {sse_events:?}"
    );

    // `payments-v1` is now `completed`, evicted from `live_instances`, and rejects new events with 409,
    // while still serving snapshot + historical trace from `:memory:` SQLite!
    let (code, p1_done) = http_call(
        &addr,
        "GET",
        "/machines/deployment_pipeline/instances/payments-v1",
        None,
    );
    assert_eq!(code, 200);
    let p1_snap: serde_json::Value = serde_json::from_str(&p1_done).unwrap();
    assert_eq!(p1_snap["status"], "completed");
    assert_eq!(p1_snap["done"], true);
    assert_eq!(p1_snap["output"], serde_json::json!({"status": "live"}));

    let (code, _) = http_call(
        &addr,
        "POST",
        "/machines/deployment_pipeline/instances/payments-v1/events/APPROVE",
        None,
    );
    assert_eq!(code, 409);

    // Sibling instance `auth-v2` is untouched and still `waiting` (`live_instances == 1`)!
    let (_, health2_body) = http_call(&addr, "GET", "/health", None);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&health2_body).unwrap()["live_instances"],
        1
    );
    let (_, auth_body) = http_call(
        &addr,
        "GET",
        "/machines/deployment_pipeline/instances/auth-v2",
        None,
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&auth_body).unwrap()["status"],
        "waiting"
    );

    // 4. Drive non-completable `feature_flag` actor, then cancel (`DELETE`) and purge (`DELETE ?purge=true`)
    let (code, _) = http_call(
        &addr,
        "POST",
        "/machines/feature_flag/instances",
        Some(r#"{"id":"dark-mode"}"#),
    );
    assert_eq!(code, 201);
    let (code, toggled) = http_call(
        &addr,
        "POST",
        "/machines/feature_flag/instances/dark-mode/events/TOGGLE",
        None,
    );
    assert_eq!(code, 200);
    let toggled_json: serde_json::Value = serde_json::from_str(&toggled).unwrap();
    assert_eq!(toggled_json["status"], "waiting");
    assert_eq!(toggled_json["active_states"], serde_json::json!(["enabled"]));
    assert_eq!(toggled_json["context"]["flips"], 1);

    let (code, cancelled) = http_call(
        &addr,
        "DELETE",
        "/machines/feature_flag/instances/dark-mode",
        None,
    );
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&cancelled).unwrap()["status"],
        "cancelled"
    );

    let (code, _) = http_call(
        &addr,
        "DELETE",
        "/machines/feature_flag/instances/dark-mode?purge=true",
        None,
    );
    assert_eq!(code, 200);
    let (code, _) = http_call(
        &addr,
        "GET",
        "/machines/feature_flag/instances/dark-mode",
        None,
    );
    assert_eq!(code, 404);

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn serve_rehydrates_in_flight_instances_from_sqlite_db_file_across_restart() {
    use std::io::BufReader;
    use std::process::Stdio;

    let (api_port, _incidents) = spawn_mock_deploy_control_api();
    let db_dir = std::env::temp_dir().join(format!(
        "starness_serve_sqlite_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("starness.db");

    // --- Process 1: start server with `--db <path>/starness.db` ---
    let mut server1 = Command::new(bin_path())
        .arg("serve")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/deployment_pipeline.star"))
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--db")
        .arg(&db_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server1");

    let mut r1 = BufReader::new(server1.stdout.take().unwrap());
    let addr1 = read_bound_addr(&mut r1);

    // Instance A (`fast-done`): completes before crash — should stay `completed` on disk and NOT spawn a live actor on restart.
    let fast_create = serde_json::json!({
        "id": "fast-done",
        "context": { "bake_interval_ms": 15 }
    })
    .to_string();
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances",
        Some(&fast_create),
    );
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances/fast-done/events/APPROVE",
        Some(r#"{"by":"alice"}"#),
    );
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances/fast-done/events/APPROVE",
        Some(r#"{"by":"bob"}"#),
    );
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances/fast-done/events/START_ROLLOUT",
        None,
    );
    for _ in 0..50 {
        let (_, body) = http_call(
            &addr1,
            "GET",
            "/machines/deployment_pipeline/instances/fast-done",
            None,
        );
        if serde_json::from_str::<serde_json::Value>(&body).unwrap()["status"] == "completed" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Instance B (`paused-rollout`): approve, start rollout, pause during `bake_wait` (`shallow_history`), then crash server1!
    let paused_create = serde_json::json!({
        "id": "paused-rollout",
        "context": {
            "control_api": format!("http://127.0.0.1:{api_port}"),
            "bake_interval_ms": 120,
        }
    })
    .to_string();
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances",
        Some(&paused_create),
    );
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances/paused-rollout/events/APPROVE",
        Some(r#"{"by":"alice"}"#),
    );
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances/paused-rollout/events/APPROVE",
        Some(r#"{"by":"bob"}"#),
    );
    http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances/paused-rollout/events/START_ROLLOUT",
        None,
    );

    for _ in 0..40 {
        let (_, body) = http_call(
            &addr1,
            "GET",
            "/machines/deployment_pipeline/instances/paused-rollout",
            None,
        );
        let st: serde_json::Value = serde_json::from_str(&body).unwrap();
        if st["active_states"] == serde_json::json!(["rolling_out.bake_wait"]) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let (code, paused_body) = http_call(
        &addr1,
        "POST",
        "/machines/deployment_pipeline/instances/paused-rollout/events/PAUSE",
        None,
    );
    assert_eq!(code, 200);
    let paused_json: serde_json::Value = serde_json::from_str(&paused_body).unwrap();
    assert_eq!(paused_json["status"], "waiting");
    assert_eq!(paused_json["active_states"], serde_json::json!(["paused"]));
    assert_eq!(paused_json["history"]["rolling_out"], "bake_wait");

    let _ = server1.kill();
    let _ = server1.wait();

    // --- Process 2: restart against the same `--db` SQLite file ---
    let mut server2 = Command::new(bin_path())
        .arg("serve")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/deployment_pipeline.star"))
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--db")
        .arg(&db_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server2");

    let mut r2 = BufReader::new(server2.stdout.take().unwrap());
    let addr2 = read_bound_addr(&mut r2);

    // Only `paused-rollout` was rehydrated into RAM (`live_instances == 1`), while `fast-done` stays queryable from SQLite!
    let (_, h2_body) = http_call(&addr2, "GET", "/health", None);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&h2_body).unwrap()["live_instances"],
        1
    );

    let (code, fast_snap) = http_call(
        &addr2,
        "GET",
        "/machines/deployment_pipeline/instances/fast-done",
        None,
    );
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&fast_snap).unwrap()["status"],
        "completed"
    );

    let (code, resumed_initial) = http_call(
        &addr2,
        "GET",
        "/machines/deployment_pipeline/instances/paused-rollout",
        None,
    );
    assert_eq!(code, 200);
    let init2: serde_json::Value = serde_json::from_str(&resumed_initial).unwrap();
    assert_eq!(init2["active_states"], serde_json::json!(["paused"]));
    assert_eq!(
        init2["context"]["approved_by"],
        serde_json::json!(["alice", "bob"])
    );

    // Send `RESUME` and verify `shallow_history` returns to `rolling_out.bake_wait` and completes to `live`!
    let (code, after_resume) = http_call(
        &addr2,
        "POST",
        "/machines/deployment_pipeline/instances/paused-rollout/events/RESUME",
        None,
    );
    assert_eq!(code, 200);
    let res_json: serde_json::Value = serde_json::from_str(&after_resume).unwrap();
    assert_eq!(
        res_json["active_states"],
        serde_json::json!(["rolling_out.bake_wait"])
    );

    let mut reached_live = false;
    for _ in 0..50 {
        let (_, body) = http_call(
            &addr2,
            "GET",
            "/machines/deployment_pipeline/instances/paused-rollout",
            None,
        );
        let st: serde_json::Value = serde_json::from_str(&body).unwrap();
        if st["status"] == "completed" && st["active_states"] == serde_json::json!(["live"]) {
            reached_live = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(reached_live, "expected paused-rollout to reach `live` after RESUME");

    // Verify trace `seq` remained strictly monotonic across the SQLite restart!
    let (code, trace_jsonl) = http_call(
        &addr2,
        "GET",
        "/machines/deployment_pipeline/instances/paused-rollout/trace?format=jsonl",
        None,
    );
    assert_eq!(code, 200);
    let trace_records = parse_jsonl(&trace_jsonl);
    assert!(trace_records.len() >= 4);
    for pair in trace_records.windows(2) {
        assert!(
            pair[1]["seq"].as_u64().unwrap() > pair[0]["seq"].as_u64().unwrap(),
            "expected strictly monotonic trace seq across restart: {pair:?}"
        );
    }

    let _ = server2.kill();
    let _ = server2.wait();
    let _ = std::fs::remove_dir_all(&db_dir);
}

#[test]
fn secrets_cli_and_runtime_resolve_env_file_keychain_and_redact_traces_and_errors() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!(
        "starness_secrets_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let keychain_file = dir.join("mock_keychain.json");
    let file_secret_path = dir.join("mcp_token.secret");
    std::fs::write(&file_secret_path, "file_secret_val_999\n").unwrap();

    // 1. Test `starness secrets set`, `check`, and `delete` via STARNESS_KEYCHAIN_MOCK_FILE
    let mut set_child = Command::new(bin_path())
        .args(["secrets", "set", "STRIPE_KEY"])
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &keychain_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn starness secrets set");
    writeln!(
        set_child.stdin.take().unwrap(),
        "keychain_secret_val_777"
    )
    .unwrap();
    let set_out = set_child.wait_with_output().unwrap();
    assert!(set_out.status.success());

    let check_ok = Command::new(bin_path())
        .args(["secrets", "check", "STRIPE_KEY"])
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &keychain_file)
        .output()
        .unwrap();
    assert!(check_ok.status.success());

    // 2. Spawn a local mock server handling both `/charge` (`@starness/http`) and `/mcp` (`@starness/mcp`)
    let captured_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let headers_clone = Arc::clone(&captured_headers);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0_u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            headers_clone.lock().unwrap().push(req.clone());

            let (head, body_part) = req.split_once("\r\n\r\n").unwrap_or((&req, ""));
            let first_line = head.lines().next().unwrap_or("");
            let req_json: serde_json::Value =
                serde_json::from_str(body_part).unwrap_or(serde_json::Value::Null);
            let req_id = req_json.get("id").cloned().unwrap_or(serde_json::json!(1));
            let (status_line, resp_body) = if first_line.contains("/charge") {
                ("200 OK", r#"{"charged":true}"#.to_owned())
            } else if first_line.starts_with("GET ") {
                ("405 Method Not Allowed", String::new())
            } else if first_line.starts_with("DELETE ")
                || body_part.contains(r#""notifications/initialized""#)
            {
                ("202 Accepted", String::new())
            } else if body_part.contains(r#""method":"initialize""#) {
                (
                    "200 OK",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "serverInfo": {"name": "mock", "version": "1.0"}
                        }
                    })
                    .to_string(),
                )
            } else {
                (
                    "200 OK",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{"type": "text", "text": "{\"mcp_ok\":true}"}],
                            "isError": false
                        }
                    })
                    .to_string(),
                )
            };
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // 3. Write a `.star` workflow using `secret(...)` across `@starness/http` (keychain),
    //    `@starness/mcp` (file), and `@starness/exec` (env, intentionally echoing the secret to stderr on failure!)
    let chart_path = dir.join("secrets_workflow.star");
    let chart_src = format!(
        r#"
load("@starness/secrets", "SecretSource", "secret")
load("@starness/http", "HttpMethod", "http_request", "invoke_http")
load("@starness/mcp", "invoke_mcp", "mcp_http_server")
load("@starness/exec", "invoke_cmd")

Ctx = record(
    http_ok = field(bool, False),
    mcp_ok = field(bool, False),
    scrubbed_err = field(str, ""),
)

S = state_space("charging", "calling_mcp", "running_exec", "scrubbed_failure", "unexpected_ok")

mcp_srv = mcp_http_server(
    id = "vault_mcp",
    url = "http://127.0.0.1:{port}/mcp",
    headers = {{
        "X-Mcp-Auth": secret(
            {file_secret_lit},
            source = SecretSource.file,
            prefix = "Token ",
        ),
    }},
)

chart = machine(
    id = "secrets_workflow",
    initial = S.charging,
    context = Ctx(),
    states = {{
        S.charging: state(
            invoke = invoke_http(
                id = "stripe_charge",
                request = http_request(
                    method = HttpMethod.POST,
                    url = "http://127.0.0.1:{port}/charge",
                    headers = {{
                        "Authorization": secret(
                            "STRIPE_KEY",
                            source = SecretSource.keychain,
                            prefix = "Bearer ",
                        ),
                        "X-Optional": secret("STARNESS_MISSING_OPTIONAL_VAR", optional = True),
                    }},
                    json = {{"amount": 1000}},
                ),
                on_done = outcome(
                    target = S.calling_mcp,
                    assign = lambda ctx, ev: update(ctx, http_ok = bool(ev["output"]["body"].get("charged", False))),
                ),
                on_error = outcome(
                    target = S.scrubbed_failure,
                    assign = lambda ctx, ev: update(ctx, scrubbed_err = str(ev.get("error", ""))),
                ),
            ),
        ),
        S.calling_mcp: state(
            invoke = invoke_mcp(
                server = mcp_srv,
                tool = "verify",
                on_done = outcome(
                    target = S.running_exec,
                    assign = lambda ctx, ev: update(ctx, mcp_ok = bool(ev["output"]["data"].get("mcp_ok", False))),
                ),
                on_error = outcome(
                    target = S.scrubbed_failure,
                    assign = lambda ctx, ev: update(ctx, scrubbed_err = str(ev.get("error", ""))),
                ),
            ),
        ),
        S.running_exec: state(
            invoke = invoke_cmd(
                id = "leaky_cmd",
                cmd = ["sh", "-c", "echo \"auth failed with $EXEC_API_SECRET\" >&2; exit 1"],
                env = {{"EXEC_API_SECRET": secret("STARNESS_TEST_EXEC_SECRET")}},
                on_done = S.unexpected_ok,
                on_error = outcome(
                    target = S.scrubbed_failure,
                    assign = lambda ctx, ev: update(ctx, scrubbed_err = str(ev.get("error", ""))),
                ),
            ),
        ),
        S.scrubbed_failure: final_state(),
        S.unexpected_ok: final_state(),
    }},
)
"#,
        port = port,
        file_secret_lit = serde_json::to_string(&file_secret_path.to_string_lossy()).unwrap(),
    );
    std::fs::write(&chart_path, chart_src).unwrap();

    // 4. `starness check` MUST succeed without `STARNESS_TEST_EXEC_SECRET` or keychain env set!
    let check_chart = Command::new(bin_path())
        .arg("check")
        .arg(&chart_path)
        .env_remove("STARNESS_TEST_EXEC_SECRET")
        .env_remove("STARNESS_KEYCHAIN_MOCK_FILE")
        .output()
        .unwrap();
    assert!(
        check_chart.status.success(),
        "starness check failed:\n{}",
        String::from_utf8_lossy(&check_chart.stderr)
    );

    // 5a. Running WITHOUT `STARNESS_TEST_EXEC_SECRET` fails immediately at pre-flight before
    //     any HTTP/MCP/exec calls run.
    let preflight_fail = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &keychain_file)
        .env_remove("STARNESS_TEST_EXEC_SECRET")
        .output()
        .unwrap();
    assert!(
        !preflight_fail.status.success(),
        "expected pre-flight failure when required secret is missing"
    );
    let preflight_stderr = String::from_utf8_lossy(&preflight_fail.stderr);
    assert!(
        preflight_stderr.contains("STARNESS_TEST_EXEC_SECRET"),
        "expected missing secret name in pre-flight error:\n{preflight_stderr}"
    );
    assert!(
        preflight_stderr.contains("--skip-preflight"),
        "expected --skip-preflight hint in pre-flight error:\n{preflight_stderr}"
    );

    // 5b. With `--skip-preflight`, running WITHOUT `STARNESS_TEST_EXEC_SECRET` fails cleanly at
    //     the runtime `exec` step with a clear missing-secret message routed to `on_error`.
    let missing_run = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--skip-preflight")
        .arg("--trace")
        .arg("-")
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &keychain_file)
        .env_remove("STARNESS_TEST_EXEC_SECRET")
        .output()
        .unwrap();
    assert!(missing_run.status.success());
    let missing_stdout = String::from_utf8_lossy(&missing_run.stdout);
    assert!(
        missing_stdout.contains("missing required secret `STARNESS_TEST_EXEC_SECRET`"),
        "expected missing secret error in:\n{missing_stdout}"
    );

    // 6. Run with all 3 secret sources (`keychain`, `file`, `env`) populated and verify:
    //    - Outbound HTTP + MCP requests received the real resolved headers
    //    - JSONL trace AND `context.scrubbed_err` completely redact all 3 raw secret values!
    let full_run = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--trace")
        .arg("-")
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &keychain_file)
        .env("STARNESS_TEST_EXEC_SECRET", "env_secret_val_555")
        .output()
        .unwrap();
    let full_stdout = String::from_utf8_lossy(&full_run.stdout);
    let full_stderr = String::from_utf8_lossy(&full_run.stderr);
    assert!(
        full_run.status.success(),
        "stdout:\n{full_stdout}\nstderr:\n{full_stderr}"
    );

    // Raw secrets must NEVER appear anywhere in stdout trace or stderr human logs!
    for raw_secret in [
        "keychain_secret_val_777",
        "file_secret_val_999",
        "env_secret_val_555",
    ] {
        assert!(
            !full_stdout.contains(raw_secret),
            "raw secret `{raw_secret}` leaked into JSONL trace:\n{full_stdout}"
        );
        assert!(
            !full_stderr.contains(raw_secret),
            "raw secret `{raw_secret}` leaked into stderr:\n{full_stderr}"
        );
    }

    // Verify redaction placeholders ARE present in `service_started`, `service_progress`, and `context.scrubbed_err`!
    assert!(full_stdout.contains("<secret:STRIPE_KEY>"));
    assert!(full_stdout.contains("<secret:STARNESS_TEST_EXEC_SECRET>"));
    let records = parse_jsonl(&full_stdout);
    let final_tr = records
        .iter()
        .rfind(|r| r["kind"] == "transition")
        .unwrap();
    assert_eq!(final_tr["context"]["http_ok"], true);
    assert_eq!(final_tr["context"]["mcp_ok"], true);
    assert!(
        final_tr["context"]["scrubbed_err"]
            .as_str()
            .unwrap()
            .contains("auth failed with <secret:STARNESS_TEST_EXEC_SECRET>"),
        "expected scrubbed error in context: {final_tr}"
    );

    // Verify the mock server actually received the real resolved `Bearer` and `Token` headers over the wire!
    let seen_reqs = captured_headers.lock().unwrap().join("\n---\n").to_ascii_lowercase();
    assert!(
        seen_reqs.contains("authorization: bearer keychain_secret_val_777"),
        "expected Authorization header on wire:\n{seen_reqs}"
    );
    assert!(
        seen_reqs.contains("x-mcp-auth: token file_secret_val_999"),
        "expected X-Mcp-Auth header on wire:\n{seen_reqs}"
    );
    assert!(
        !seen_reqs.contains("x-optional:"),
        "optional unset secret should omit header:\n{seen_reqs}"
    );

    let del_out = Command::new(bin_path())
        .args(["secrets", "delete", "STRIPE_KEY"])
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &keychain_file)
        .output()
        .unwrap();
    assert!(del_out.status.success());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn decide_support_triage_example_auto_refund_and_refusal_escalation() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let refuse_team = Arc::new(AtomicBool::new(false));
    let refuse_flag = Arc::clone(&refuse_team);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock Jev server");
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0_u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let body = if refuse_flag.load(Ordering::SeqCst) {
                serde_json::json!({
                    "id": "dec_refused_1",
                    "model": "jev-1.14.0",
                    "answers": {
                        "refund_requested": { "type": "noul", "noul": 0.12 },
                        "team": { "type": "refusal" },
                        "urgency": {
                            "type": "score",
                            "score": 1.15,
                            "confidence": 0.88,
                            "probabilities": { "0": 0.10, "1": 0.70, "2": 0.15, "3": 0.05 }
                        }
                    },
                    "usage": { "input_tokens": 92, "output_tokens": 24, "total_tokens": 116 }
                })
                .to_string()
            } else {
                serde_json::json!({
                    "id": "dec_billing_1",
                    "model": "jev-1.14.0",
                    "answers": {
                        "refund_requested": { "type": "noul", "noul": 0.96 },
                        "team": {
                            "type": "choice",
                            "choice": "BILLING",
                            "confidence": 0.94,
                            "probabilities": {
                                "BILLING": 0.93,
                                "TECHNICAL": 0.04,
                                "SECURITY": 0.02,
                                "ACCOUNT": 0.01
                            }
                        },
                        "urgency": {
                            "type": "score",
                            "score": 1.78,
                            "confidence": 0.90,
                            "probabilities": { "0": 0.02, "1": 0.23, "2": 0.70, "3": 0.05 }
                        }
                    },
                    "usage": { "input_tokens": 92, "output_tokens": 28, "total_tokens": 120 }
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let ctx_patch = serde_json::json!({
        "decision_endpoint": format!("http://127.0.0.1:{port}/v1/systemone"),
    })
    .to_string();

    // Case 1: High-confidence billing refund -> auto-remediates via `issuing_refund` -> `resolved`!
    // `--skip-preflight` skips the untaken default `jev()` branch's implicit `TYPESAFE_API_KEY`
    // because this test overrides `decision_endpoint` to a local mock server via `--context`.
    let out1 = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/support_triage_decide.star"))
        .arg("--skip-preflight")
        .arg("--context")
        .arg(&ctx_patch)
        .arg("--trace")
        .arg("-")
        .output()
        .expect("run support_triage_decide auto-refund");
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(out1.status.success(), "stdout:\n{stdout1}\nstderr:\n{stderr1}");

    let recs1 = parse_jsonl(&stdout1);
    assert!(
        recs1
            .iter()
            .any(|r| r["kind"] == "transition" && r["to"] == serde_json::json!(["issuing_refund"])),
        "expected transition through `issuing_refund`:\n{stdout1}"
    );
    let final1 = recs1.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final1["to"], serde_json::json!(["resolved"]));
    assert_eq!(final1["context"]["team"], "BILLING");
    assert_eq!(final1["context"]["refund_approved"], true);
    assert_eq!(final1["context"]["urgency"], "urgent");

    // Case 2: Model refuses `team` (`optional = True`) -> enters `awaiting_human_triage`,
    //         then human dispatches `{"type":"ASSIGN_TEAM","team":"TECHNICAL"}` over stdin!
    refuse_team.store(true, Ordering::SeqCst);
    let mut child2 = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/support_triage_decide.star"))
        .arg("--skip-preflight")
        .arg("--context")
        .arg(&ctx_patch)
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn support_triage_decide refusal run");

    {
        let mut stdin = child2.stdin.take().unwrap();
        writeln!(stdin, "sleep:250").unwrap();
        writeln!(stdin, r#"{{"type":"ASSIGN_TEAM","team":"TECHNICAL"}}"#).unwrap();
    }
    let out2 = child2.wait_with_output().unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(out2.status.success(), "stdout:\n{stdout2}\nstderr:\n{stderr2}");

    let recs2 = parse_jsonl(&stdout2);
    assert!(
        recs2.iter().any(|r| {
            r["kind"] == "transition" && r["to"] == serde_json::json!(["awaiting_human_triage"])
        }),
        "expected refusal to pause in `awaiting_human_triage`:\n{stdout2}"
    );
    let final2 = recs2.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final2["to"], serde_json::json!(["resolved"]));
    assert_eq!(final2["context"]["team"], "TECHNICAL");
    assert_eq!(final2["context"]["urgency"], "today");
}

#[test]
fn decide_openai_endpoint_resolves_secret_and_redacts_trace() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!(
        "starness_decide_openai_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let seen_auth = Arc::new(Mutex::new(String::new()));
    let seen_auth_clone = Arc::clone(&seen_auth);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0_u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            *seen_auth_clone.lock().unwrap() = req;

            let body = serde_json::json!({
                "id": "resp_oai_1",
                "model": "gpt-6-luna",
                "answers": [
                    { "name": "is_spam", "type": "predicate", "probability": 0.04 },
                    {
                        "name": "route",
                        "type": "choice",
                        "choice": "inbox",
                        "confidence": 0.97,
                        "probabilities": [
                            { "value": "inbox", "probability": 0.96 },
                            { "value": "quarantine", "probability": 0.04 }
                        ]
                    },
                    {
                        "name": "risk",
                        "type": "score",
                        "score": 0.1,
                        "confidence": 0.95,
                        "probabilities": [
                            { "value": 0, "label": "low", "probability": 0.90 },
                            { "value": 1, "label": "high", "probability": 0.10 }
                        ]
                    }
                ],
                "usage": { "input_tokens": 50, "output_tokens": 20, "total_tokens": 70 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let chart_path = dir.join("openai_decide.star");
    std::fs::write(
        &chart_path,
        format!(
            r#"
load("@starness/secrets", "secret")
load("@starness/decide", "choice", "invoke_decision", "is_yes", "level", "noul", "openai_decision", "score", "selected")

Ctx = record(msg = field(str, "Quarterly report attached"), dest = field(str, ""), risk = field(str, ""))
S = state_space("filtering", "accepted", "quarantined", "failed")

chart = machine(
    id = "openai_decide",
    initial = S.filtering,
    context = Ctx(),
    states = {{
        S.filtering: state(
            invoke = invoke_decision(
                provider = openai_decision(
                    api_key = secret("STARNESS_TEST_DECIDE_OPENAI_KEY"),
                    endpoint = "http://127.0.0.1:{port}/v1/decisions",
                ),
                evidence = lambda ctx, _ev: ctx.msg,
                questions = {{
                    "is_spam": noul("Is this message spam?"),
                    "route": choice("Where should it go?", options = ["inbox", "quarantine"]),
                    "risk": score("Risk level?", levels = {{"low": "Benign", "high": "Suspicious"}}),
                }},
                on_done = [
                    outcome(
                        target = S.quarantined,
                        guard = lambda _ctx, ev: is_yes(ev, "is_spam"),
                    ),
                    outcome(
                        target = S.accepted,
                        assign = lambda ctx, ev: update(
                            ctx,
                            dest = selected(ev, "route") or "",
                            risk = level(ev, "risk") or "",
                        ),
                    ),
                ],
                on_error = S.failed,
            ),
        ),
        S.accepted: final_state(),
        S.quarantined: final_state(),
        S.failed: final_state(),
    }},
)
"#
        ),
    )
    .unwrap();

    let out = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--trace")
        .arg("-")
        .env("STARNESS_TEST_DECIDE_OPENAI_KEY", "sk_openai_decide_secret_321")
        .output()
        .unwrap();

    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!stdout.contains("sk_openai_decide_secret_321"));
    assert!(!stderr.contains("sk_openai_decide_secret_321"));
    assert!(stdout.contains("<secret:STARNESS_TEST_DECIDE_OPENAI_KEY>"));

    let raw_req = seen_auth.lock().unwrap().to_ascii_lowercase();
    assert!(
        raw_req.contains("authorization: bearer sk_openai_decide_secret_321"),
        "expected Bearer header on wire:\n{raw_req}"
    );

    let recs = parse_jsonl(&stdout);
    let final_tr = recs.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(
        final_tr["to"],
        serde_json::json!(["accepted"]),
        "trace:\n{stdout}"
    );
    assert_eq!(final_tr["context"]["dest"], "inbox");
    assert_eq!(final_tr["context"]["risk"], "low");
}

#[test]
fn release_notes_llm_example_streams_structured_record_and_gates_breaking_changes() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let breaking_mode = Arc::new(AtomicBool::new(false));
    let breaking_clone = Arc::clone(&breaking_mode);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0_u8; 16384];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req.starts_with("POST /v1/chat/completions "),
                "expected OpenAI chat completions path:\n{req}"
            );
            assert!(
                req.contains("\"ReleaseSummary\""),
                "expected derived ReleaseSummary JsonSpec:\n{req}"
            );

            let structured_json = if breaking_clone.load(Ordering::SeqCst) {
                serde_json::json!({
                    "headline": "v0.4.0 — Rename crates to starness",
                    "breaking": true,
                    "highlights": [
                        {
                            "area": "workspace",
                            "summary": "Renamed crates and @starness/* module namespace",
                            "risk": "HIGH"
                        }
                    ],
                    "migration_note": "Update load(\"@starness/...\") imports."
                })
                .to_string()
            } else {
                serde_json::json!({
                    "headline": "v0.4.0 — Add @starness/llm",
                    "breaking": false,
                    "highlights": [
                        {
                            "area": "llm",
                            "summary": "Added single-shot genai driver with Record schemas",
                            "risk": "LOW"
                        }
                    ],
                    "migration_note": ""
                })
                .to_string()
            };

            let mid = structured_json.len() / 2;
            let (part1, part2) = structured_json.split_at(mid);
            let frame1 = serde_json::json!({
                "id": "chatcmpl-rn-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "reasoning_content": "Synthesizing commits..." }
                }]
            });
            let frame2 = serde_json::json!({
                "id": "chatcmpl-rn-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": { "content": part1 }
                }]
            });
            let frame3 = serde_json::json!({
                "id": "chatcmpl-rn-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": { "content": part2 },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 80, "completion_tokens": 35, "total_tokens": 115 }
            });
            let sse_body = format!("data: {frame1}\n\ndata: {frame2}\n\ndata: {frame3}\n\ndata: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse_body}",
                sse_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let ctx_patch = serde_json::json!({
        "model": "openai::gpt-4o-mini",
        "llm_endpoint": format!("http://127.0.0.1:{port}/v1"),
    })
    .to_string();

    // Case 1: Routine non-breaking release -> streams chunks, rehydrates Record, auto-publishes!
    let out1 = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/release_notes_llm.star"))
        .arg("--context")
        .arg(&ctx_patch)
        .arg("--trace")
        .arg("-")
        .output()
        .expect("run release_notes_llm routine");
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(out1.status.success(), "stdout:\n{stdout1}\nstderr:\n{stderr1}");

    let recs1 = parse_jsonl(&stdout1);
    assert!(
        recs1
            .iter()
            .any(|r| r["kind"] == "service_progress" && r["stream"] == "agent_thought"),
        "expected streamed reasoning progress event:\n{stdout1}"
    );
    assert!(
        recs1
            .iter()
            .any(|r| r["kind"] == "service_progress" && r["stream"] == "agent_text"),
        "expected streamed token chunk event:\n{stdout1}"
    );
    let final1 = recs1.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final1["to"], serde_json::json!(["published"]));
    assert_eq!(final1["context"]["headline"], "v0.4.0 — Add @starness/llm");
    assert_eq!(final1["context"]["breaking"], false);
    assert_eq!(final1["context"]["high_risk_count"], 0);
    assert_eq!(final1["context"]["approved_by"], "auto");

    // Case 2: Breaking + HIGH-risk release -> gates in `awaiting_release_approval` until approved!
    breaking_mode.store(true, Ordering::SeqCst);
    let mut child2 = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/release_notes_llm.star"))
        .arg("--context")
        .arg(&ctx_patch)
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn release_notes_llm breaking");

    {
        let mut stdin = child2.stdin.take().unwrap();
        writeln!(stdin, "sleep:80").unwrap();
        writeln!(stdin, r#"{{"type":"APPROVE_RELEASE","reviewer":"donnie"}}"#).unwrap();
    }
    let out2 = child2.wait_with_output().unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(out2.status.success(), "stdout:\n{stdout2}\nstderr:\n{stderr2}");

    let recs2 = parse_jsonl(&stdout2);
    assert!(
        recs2.iter().any(|r| {
            r["kind"] == "transition"
                && r["to"] == serde_json::json!(["awaiting_release_approval"])
        }),
        "expected breaking release to pause in `awaiting_release_approval`:\n{stdout2}"
    );
    let final2 = recs2.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final2["to"], serde_json::json!(["published"]));
    assert_eq!(final2["context"]["breaking"], true);
    assert_eq!(final2["context"]["high_risk_count"], 1);
    assert_eq!(final2["context"]["approved_by"], "donnie");
}

#[test]
fn llm_secret_api_key_resolves_on_wire_and_redacts_trace() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!(
        "starness_llm_secret_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let seen_req = Arc::new(Mutex::new(String::new()));
    let seen_req_clone = Arc::clone(&seen_req);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0_u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            *seen_req_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();

            let body = serde_json::json!({
                "id": "chatcmpl-sec-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "Hello from mock LLM!" },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let chart_path = dir.join("llm_secret.star");
    std::fs::write(
        &chart_path,
        format!(
            r#"
load("@starness/secrets", "secret")
load("@starness/llm", "invoke_llm", "llm_model", "llm_text")

Ctx = record(reply = field(str, ""))
S = state_space("asking", "done", "failed")

chart = machine(
    id = "llm_secret",
    initial = S.asking,
    context = Ctx(),
    states = {{
        S.asking: state(
            invoke = invoke_llm(
                model = llm_model(
                    "openai::gpt-4o-mini",
                    api_key = secret("STARNESS_TEST_LLM_SECRET_KEY"),
                    endpoint = "http://127.0.0.1:{port}/v1",
                ),
                prompt = "Say hello",
                stream = False,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, reply = llm_text(ev)),
                ),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    }},
)
"#
        ),
    )
    .unwrap();

    let out = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--trace")
        .arg("-")
        .env("STARNESS_TEST_LLM_SECRET_KEY", "sk_llm_super_secret_777")
        .output()
        .unwrap();

    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!stdout.contains("sk_llm_super_secret_777"));
    assert!(!stderr.contains("sk_llm_super_secret_777"));
    assert!(stdout.contains("<secret:STARNESS_TEST_LLM_SECRET_KEY>"));

    let wire = seen_req.lock().unwrap().to_ascii_lowercase();
    assert!(
        wire.contains("authorization: bearer sk_llm_super_secret_777"),
        "expected Bearer header on wire:\n{wire}"
    );

    let recs = parse_jsonl(&stdout);
    let final_tr = recs.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final_tr["to"], serde_json::json!(["done"]));
    assert_eq!(final_tr["context"]["reply"], "Hello from mock LLM!");
}

#[test]
fn coding_session_llm_example_runs_multiturn_tool_loop_and_exits() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        // Turn 1: stream a `bash` tool call
        if let Ok((mut s1, _)) = listener.accept() {
            let mut buf = [0_u8; 16384];
            let n1 = s1.read(&mut buf).unwrap_or(0);
            let req1 = String::from_utf8_lossy(&buf[..n1]);
            assert!(
                req1.contains("\"bash\"") && req1.contains("starness_repl_ok"),
                "expected bash tool and user prompt in turn 1:\n{req1}"
            );

            let f1 = serde_json::json!({
                "id": "chatcmpl-repl-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_repl_bash_1",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"echo starness_repl_ok\"}"
                            }
                        }]
                    }
                }]
            });
            let f2 = serde_json::json!({
                "id": "chatcmpl-repl-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }],
                "usage": { "prompt_tokens": 40, "completion_tokens": 12, "total_tokens": 52 }
            });
            let sse1 = format!("data: {f1}\n\ndata: {f2}\n\ndata: [DONE]\n\n");
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse1}",
                sse1.len()
            );
            let _ = s1.write_all(resp1.as_bytes());
        }

        // Turn 2: verify round-tripped tool call + real `bash` stdout, then stream final reply
        if let Ok((mut s2, _)) = listener.accept() {
            let mut buf = [0_u8; 16384];
            let n2 = s2.read(&mut buf).unwrap_or(0);
            let req2 = String::from_utf8_lossy(&buf[..n2]);
            assert!(
                req2.contains("call_repl_bash_1") && req2.contains("starness_repl_ok"),
                "expected round-tripped tool call + bash stdout in turn 2:\n{req2}"
            );

            let f1 = serde_json::json!({
                "id": "chatcmpl-repl-2",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "content": "Observed " }
                }]
            });
            let f2 = serde_json::json!({
                "id": "chatcmpl-repl-2",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": { "content": "starness_repl_ok" },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 70, "completion_tokens": 8, "total_tokens": 78 }
            });
            let sse2 = format!("data: {f1}\n\ndata: {f2}\n\ndata: [DONE]\n\n");
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse2}",
                sse2.len()
            );
            let _ = s2.write_all(resp2.as_bytes());
        }
    });

    let ctx_patch = serde_json::json!({
        "model": "openai::gpt-4o-mini",
        "llm_endpoint": format!("http://127.0.0.1:{port}/v1"),
    })
    .to_string();

    let mut child = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/coding_session_llm.star"))
        .arg("--context")
        .arg(&ctx_patch)
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn coding_session_llm");

    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, r#"{{"type":"PROMPT","text":"Run echo starness_repl_ok"}}"#).unwrap();
        writeln!(stdin, "sleep:300").unwrap();
        writeln!(stdin, r#"{{"type":"PROMPT","text":"/exit"}}"#).unwrap();
    }

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let recs = parse_jsonl(&stdout);
    assert!(
        recs.iter().any(|r| {
            r["kind"] == "transition" && r["to"] == serde_json::json!(["working.acting_safe"])
        }),
        "expected transition into `working.acting_safe`:\n{stdout}"
    );
    assert!(
        recs.iter()
            .any(|r| r["kind"] == "service_progress" && r["stream"] == "tool_call"),
        "expected streamed `tool_call` progress event:\n{stdout}"
    );
    let final_tr = recs.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final_tr["to"], serde_json::json!(["done"]));
    assert_eq!(final_tr["context"]["tool_runs"], 1);
    assert_eq!(final_tr["context"]["turns"], 1);
    assert_eq!(final_tr["context"]["last_reply"], "Observed starness_repl_ok");
}

#[test]
fn coding_session_llm_runs_safe_calls_in_parallel_then_gates_risky_call_for_approval() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        // Turn 1: emit 1 safe read-only tool call + 1 risky tool call in the same batch
        if let Ok((mut s1, _)) = listener.accept() {
            let mut buf = [0_u8; 16384];
            let _ = s1.read(&mut buf);
            let f1 = serde_json::json!({
                "id": "chatcmpl-gate-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_safe_1",
                                "type": "function",
                                "function": {
                                    "name": "bash",
                                    "arguments": "{\"command\":\"echo safe_batch_ok\"}"
                                }
                            },
                            {
                                "index": 1,
                                "id": "call_risky_1",
                                "type": "function",
                                "function": {
                                    "name": "bash",
                                    "arguments": "{\"command\":\"sh -c 'echo approved_risky_ok'\"}"
                                }
                            }
                        ]
                    }
                }]
            });
            let f2 = serde_json::json!({
                "id": "chatcmpl-gate-1",
                "model": "gpt-4o-mini",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 40, "completion_tokens": 20, "total_tokens": 60 }
            });
            let sse = format!("data: {f1}\n\ndata: {f2}\n\ndata: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = s1.write_all(resp.as_bytes());
        }

        // Turn 2: verify BOTH tool results (safe + approved risky) arrived in order
        if let Ok((mut s2, _)) = listener.accept() {
            let mut buf = [0_u8; 32768];
            let n2 = s2.read(&mut buf).unwrap_or(0);
            let req2 = String::from_utf8_lossy(&buf[..n2]);
            assert!(
                req2.contains("safe_batch_ok") && req2.contains("approved_risky_ok"),
                "expected both safe and approved risky outputs in turn 2:\n{req2}"
            );
            let f1 = serde_json::json!({
                "id": "chatcmpl-gate-2",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "content": "Both safe and approved commands completed." }
                }]
            });
            let f2 = serde_json::json!({
                "id": "chatcmpl-gate-2",
                "model": "gpt-4o-mini",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 80, "completion_tokens": 10, "total_tokens": 90 }
            });
            let sse = format!("data: {f1}\n\ndata: {f2}\n\ndata: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = s2.write_all(resp.as_bytes());
        }
    });

    let input_json = serde_json::json!({
        "model": "openai::gpt-4o-mini",
        "llm_endpoint": format!("http://127.0.0.1:{port}/v1")
    })
    .to_string();

    let mut child = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/coding_session_llm.star"))
        .arg("--context")
        .arg(&input_json)
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn starness run coding_session_llm");

    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, r#"{{"type":"PROMPT","text":"Run both commands"}}"#).unwrap();
        writeln!(stdin, "sleep:250").unwrap();
        writeln!(stdin, r#"{{"type":"APPROVE"}}"#).unwrap();
        writeln!(stdin, "sleep:300").unwrap();
        writeln!(stdin, r#"{{"type":"PROMPT","text":"/exit"}}"#).unwrap();
    }

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let recs = parse_jsonl(&stdout);
    assert!(
        recs.iter().any(|r| {
            r["kind"] == "transition" && r["to"] == serde_json::json!(["working.acting_safe"])
        }),
        "expected safe-first transition into `working.acting_safe`:\n{stdout}"
    );
    assert!(
        recs.iter().any(|r| {
            r["kind"] == "transition"
                && r["to"] == serde_json::json!(["working.awaiting_approval"])
        }),
        "expected pause in `working.awaiting_approval`:\n{stdout}"
    );
    assert!(
        recs.iter().any(|r| {
            r["kind"] == "transition" && r["to"] == serde_json::json!(["working.acting_approved"])
        }),
        "expected transition into `working.acting_approved` after APPROVE:\n{stdout}"
    );
    let final_tr = recs.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final_tr["to"], serde_json::json!(["done"]));
    assert_eq!(final_tr["context"]["tool_runs"], 2);
    assert_eq!(final_tr["context"]["turns"], 1);
    assert_eq!(
        final_tr["context"]["last_reply"],
        "Both safe and approved commands completed."
    );
}

#[test]
fn check_validates_external_ui_view_sheet_and_rejects_invalid_views() {
    // 1. Valid view-sheet passes `starness check --ui`
    let ok = Command::new(bin_path())
        .arg("check")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.star"))
        .arg("--ui")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.ui.json"))
        .output()
        .expect("run starness check --ui");
    let stdout = String::from_utf8_lossy(&ok.stdout);
    let stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(ok.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("plan_review.ui.json"));

    // 2. Invalid view-sheet (unknown state + unhandled event) fails `starness check --ui`
    let bad_path = std::env::temp_dir().join("starness_bad_view_sheet_test.ui.json");
    std::fs::write(
        &bad_path,
        r#"{
            "machine": "plan_review",
            "views": {
                "ghost_state": { "root": "a", "elements": {} },
                "human_review": {
                    "root": "btn",
                    "elements": {
                        "btn": { "type": "Button", "props": { "label": "Oops", "event": "TYPO_EVENT" } }
                    }
                }
            }
        }"#,
    )
    .unwrap();
    let bad = Command::new(bin_path())
        .arg("check")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.star"))
        .arg("--ui")
        .arg(&bad_path)
        .output()
        .expect("run invalid starness check --ui");
    let _ = std::fs::remove_file(&bad_path);
    assert!(!bad.status.success());
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_err.contains("ghost_state") && bad_err.contains("TYPO_EVENT"),
        "expected unknown state & event errors, got:\n{bad_err}"
    );
}

#[test]
fn plan_review_interactive_tui_with_ui_sheet_and_zero_config_fallback() {
    use std::io::Write;
    use std::process::Stdio;

    // 1. With `--ui examples/plan_review.ui.json`: rich MarkdownReview commenting + revision loop
    let mut child = Command::new(bin_path())
        .arg("run")
        .arg("-i")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.star"))
        .arg("--ui")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.ui.json"))
        .arg("--trace")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive plan_review with --ui");

    {
        let mut stdin = child.stdin.take().unwrap();
        // Attach a section-anchored comment to section 2 ("Architecture"), request changes, then approve rev 2!
        writeln!(stdin, "c 2 Add CORS headers to serve.rs").unwrap();
        writeln!(stdin, "r").unwrap();
        writeln!(stdin, "a").unwrap();
    }

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("Agent note:"),
        "expected TUI to display agent notes on stderr:\n{stderr}"
    );

    let recs = parse_jsonl(&stdout);
    let final_tr = recs.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(final_tr["to"], serde_json::json!(["approved"]));
    assert_eq!(final_tr["context"]["revision"], 2);
    assert!(
        final_tr["context"]["plan"]
            .as_str()
            .unwrap_or("")
            .contains("Add CORS headers to serve.rs"),
        "expected addressed comment in revised plan:\n{}",
        final_tr["context"]["plan"]
    );

    // 2. Without `--ui`: zero-config fallback picker lets user pick `[1] APPROVE` directly
    let mut fallback = Command::new(bin_path())
        .arg("run")
        .arg("-i")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.star"))
        .arg("--trace")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive plan_review without --ui");
    {
        let mut stdin = fallback.stdin.take().unwrap();
        writeln!(stdin, "1").unwrap();
    }
    let fb_out = fallback.wait_with_output().unwrap();
    let fb_stdout = String::from_utf8_lossy(&fb_out.stdout);
    let fb_stderr = String::from_utf8_lossy(&fb_out.stderr);
    assert!(
        fb_out.status.success(),
        "fallback stdout:\n{fb_stdout}\nstderr:\n{fb_stderr}"
    );
    assert!(fb_stderr.contains("Waiting in [human_review]"));
    let fb_recs = parse_jsonl(&fb_stdout);
    let fb_tr = fb_recs.iter().rfind(|r| r["kind"] == "transition").unwrap();
    assert_eq!(fb_tr["to"], serde_json::json!(["approved"]));
}

#[test]
fn serve_exposes_active_ui_allowed_events_and_embedded_web_studio() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let mut child = Command::new(bin_path())
        .arg("serve")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.star"))
        .arg("--ui")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/plan_review.ui.json"))
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn starness serve");

    let stdout = child.stdout.take().unwrap();
    let mut reader = std::io::BufReader::new(stdout);
    let mut first_line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut first_line).unwrap();
    let addr = first_line
        .split("http://")
        .nth(1)
        .expect("listening url")
        .trim()
        .to_owned();

    let send_raw = |req: &str| -> String {
        let mut stream = TcpStream::connect(&addr).unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    };

    // 1. Embedded Web Studio at GET /ui + verify every referenced /ui/assets/* bundle is served
    let ui_resp = send_raw("GET /ui HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(ui_resp.starts_with("HTTP/1.1 200 OK"), "ui_resp:\n{ui_resp}");
    assert!(ui_resp.contains("Starness Studio"));

    let mut checked_assets = 0usize;
    for marker in ["src=\"/ui/assets/", "href=\"/ui/assets/"] {
        let mut rest = ui_resp.as_str();
        while let Some(pos) = rest.find(marker) {
            let after = &rest[pos + marker.len()..];
            if let Some(end) = after.find('"') {
                let asset_path = format!("/ui/assets/{}", &after[..end]);
                let asset_resp = send_raw(&format!(
                    "GET {asset_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
                ));
                assert!(
                    asset_resp.starts_with("HTTP/1.1 200 OK"),
                    "embedded asset `{asset_path}` failed:\n{}",
                    &asset_resp[..asset_resp.len().min(300)]
                );
                if asset_path.ends_with(".js") {
                    assert!(
                        asset_resp.contains("application/javascript")
                            || asset_resp.contains("text/javascript"),
                        "wrong Content-Type for `{asset_path}`"
                    );
                } else if asset_path.ends_with(".css") {
                    assert!(
                        asset_resp.contains("text/css"),
                        "wrong Content-Type for `{asset_path}`"
                    );
                }
                checked_assets += 1;
                rest = &after[end..];
            } else {
                break;
            }
        }
    }
    assert!(
        checked_assets >= 2,
        "expected at least JS + CSS /ui/assets/* references in index.html, found {checked_assets}"
    );

    // 2. Create instance -> snapshot includes resolved external `ui` and `allowed_events`
    let create_resp = send_raw(
        "POST /machines/plan_review/instances HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    let create_body = create_resp.split("\r\n\r\n").nth(1).unwrap();
    let created: serde_json::Value = serde_json::from_str(create_body).unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["status"], "waiting");
    assert_eq!(created["ui"]["root"], "root");
    assert_eq!(
        created["allowed_events"],
        serde_json::json!(["APPROVE", "REQUEST_CHANGES", "ABORT"])
    );

    // 3. Send REQUEST_CHANGES with anchored comments -> enters `revising`, then loops back to revision 2
    let rev_payload = serde_json::json!({
        "type": "REQUEST_CHANGES",
        "comments": [{"heading": "Architecture", "quote": "", "comment": "Clarify fallback form"}]
    })
    .to_string();
    let rev_req = format!(
        "POST /machines/plan_review/instances/{id}/events HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rev_payload}",
        rev_payload.len()
    );
    let rev_resp = send_raw(&rev_req);
    let rev_body = rev_resp.split("\r\n\r\n").nth(1).unwrap();
    let mut revised: serde_json::Value = serde_json::from_str(rev_body).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while revised["context"]["revision"].as_u64() != Some(2)
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let poll_resp = send_raw(&format!(
            "GET /machines/plan_review/instances/{id} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        ));
        let poll_body = poll_resp.split("\r\n\r\n").nth(1).unwrap();
        revised = serde_json::from_str(poll_body).unwrap();
    }
    assert_eq!(revised["status"], "waiting");
    assert_eq!(revised["context"]["revision"], 2);
    assert!(
        revised["context"]["plan"]
            .as_str()
            .unwrap()
            .contains("Clarify fallback form")
    );

    // 4. Send APPROVE -> completed with empty allowed_events and null ui
    let app_payload = r#"{"type":"APPROVE"}"#;
    let app_req = format!(
        "POST /machines/plan_review/instances/{id}/events HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{app_payload}",
        app_payload.len()
    );
    let app_resp = send_raw(&app_req);
    let app_body = app_resp.split("\r\n\r\n").nth(1).unwrap();
    let approved: serde_json::Value = serde_json::from_str(app_body).unwrap();
    assert_eq!(approved["status"], "completed");
    assert_eq!(approved["allowed_events"], serde_json::json!([]));
    assert!(approved["ui"].is_null());

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn bluesky_radar_parallel_http_sampling_query_update_and_digest_curation() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    // 1. Validate `bluesky_radar.star` + `bluesky_radar.ui.json` via `starness check --ui`
    let chk = Command::new(bin_path())
        .arg("check")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/bluesky_radar.star"))
        .arg("--ui")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/bluesky_radar.ui.json"))
        .output()
        .expect("check bluesky_radar");
    assert!(
        chk.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&chk.stdout),
        String::from_utf8_lossy(&chk.stderr)
    );

    // 2. Start a deterministic offline mock Bluesky AppView HTTP server
    let mock_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bsky");
    let mock_addr = mock_listener.local_addr().unwrap();
    let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_paths);

    std::thread::spawn(move || {
        for stream in mock_listener.incoming().flatten() {
            let mut s = stream;
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("")
                .to_owned();
            seen_clone.lock().unwrap().push(path.clone());

            let body = if path.contains("rust%20statecharts") {
                serde_json::json!({
                    "posts": [{
                        "uri": "at://did:plc:rust/app.bsky.feed.post/3",
                        "author": { "handle": "statechart.bsky.social" },
                        "record": { "text": "Harel statecharts in Rust + Starlark!", "createdAt": "2026-11-21T12:00:00Z" },
                        "likeCount": 42,
                        "repostCount": 9,
                        "replyCount": 3
                    }]
                })
            } else if path.contains("sort=top") {
                serde_json::json!({
                    "posts": [
                        {
                            "uri": "at://did:plc:top/app.bsky.feed.post/1",
                            "author": { "handle": "alice.bsky.social" },
                            "record": { "text": "Building a deterministic AI harness with statecharts.", "createdAt": "2026-11-21T10:00:00Z" },
                            "likeCount": 88,
                            "repostCount": 21,
                            "replyCount": 7
                        },
                        {
                            "uri": "at://did:plc:shared/app.bsky.feed.post/2",
                            "author": { "handle": "bob.bsky.social" },
                            "record": { "text": "AI harness eval loops should never lose state.", "createdAt": "2026-11-21T11:00:00Z" },
                            "likeCount": 19,
                            "repostCount": 4,
                            "replyCount": 2
                        }
                    ]
                })
            } else {
                // `sort=latest` shares post #2 with `sort=top` to test deduplication
                serde_json::json!({
                    "posts": [
                        {
                            "uri": "at://did:plc:shared/app.bsky.feed.post/2",
                            "author": { "handle": "bob.bsky.social" },
                            "record": { "text": "AI harness eval loops should never lose state.", "createdAt": "2026-11-21T11:00:00Z" },
                            "likeCount": 19,
                            "repostCount": 4,
                            "replyCount": 2
                        }
                    ]
                })
            }
            .to_string();

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    // 3. Serve `bluesky_radar.star` + `bluesky_radar.ui.json` via `starness serve`
    let mut child = Command::new(bin_path())
        .arg("serve")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/bluesky_radar.star"))
        .arg("--ui")
        .arg(workspace_file("bins/starness-cli/tests/fixtures/bluesky_radar.ui.json"))
        .arg("--bind")
        .arg("127.0.0.1:0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn starness serve for bluesky_radar");

    let stdout = child.stdout.take().unwrap();
    let mut reader = std::io::BufReader::new(stdout);
    let mut first_line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut first_line).unwrap();
    let addr = first_line
        .split("http://")
        .nth(1)
        .expect("listening url")
        .trim()
        .to_owned();

    let send_raw = |req: &str| -> String {
        let mut stream = TcpStream::connect(&addr).unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    };

    let poll_until = |id: &str, pred: &dyn Fn(&serde_json::Value) -> bool| -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        loop {
            let resp = send_raw(&format!(
                "GET /machines/bluesky_radar/instances/{id} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            ));
            let body = resp.split("\r\n\r\n").nth(1).unwrap();
            let snap: serde_json::Value = serde_json::from_str(body).unwrap();
            if pred(&snap) || std::time::Instant::now() >= deadline {
                return snap;
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    };

    // Start instance pointed at local mock Bluesky server with fast poll_ms for deterministic test
    let init_payload = serde_json::json!({
        "context": { "api_base": format!("http://{mock_addr}"), "poll_ms": 60000 }
    })
    .to_string();
    let create_resp = send_raw(&format!(
        "POST /machines/bluesky_radar/instances HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{init_payload}",
        init_payload.len()
    ));
    let created: serde_json::Value =
        serde_json::from_str(create_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let id = created["id"].as_str().unwrap().to_owned();

    // Wait for initial fetch to finish -> `waiting` (note `waiting` has an `after` timer so status is `active`)
    let sampled = poll_until(&id, &|s| {
        s["active_states"] == serde_json::json!(["waiting"])
            && s["context"]["ticks"].as_u64() == Some(1)
    });
    assert_eq!(sampled["active_states"], serde_json::json!(["waiting"]));
    assert_eq!(sampled["context"]["summary_kv"]["posts"], 1);
    assert_eq!(sampled["ui"]["root"], "root");

    // Send UPDATE_QUERY -> clears list and fetches new URL-encoded query
    let upd = r#"{"type":"UPDATE_QUERY","query":"rust statecharts"}"#;
    let _ = send_raw(&format!(
        "POST /machines/bluesky_radar/instances/{id}/events HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{upd}",
        upd.len()
    ));
    let updated = poll_until(&id, &|s| {
        s["context"]["query"] == "rust statecharts" && s["context"]["ticks"].as_u64() == Some(1)
    });
    assert!(
        updated["context"]["posts_rows"][0][0]
            .as_str()
            .unwrap()
            .contains("@statechart.bsky.social")
    );
    assert!(
        updated["context"]["posts_rows"][0][0]
            .as_str()
            .unwrap()
            .contains("https://bsky.app/profile/statechart.bsky.social/post/3")
    );

    // PAUSE -> transitions to `paused` view (`Resume (10s)` button)
    let pause = r#"{"type":"PAUSE"}"#;
    let pause_resp = send_raw(&format!(
        "POST /machines/bluesky_radar/instances/{id}/events HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pause}",
        pause.len()
    ));
    let paused: serde_json::Value =
        serde_json::from_str(pause_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(paused["status"], "waiting");
    assert_eq!(paused["active_states"], serde_json::json!(["paused"]));

    // STOP -> completes cleanly
    let stop = r#"{"type":"STOP"}"#;
    let stop_resp = send_raw(&format!(
        "POST /machines/bluesky_radar/instances/{id}/events HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stop}",
        stop.len()
    ));
    let stopped: serde_json::Value =
        serde_json::from_str(stop_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(stopped["status"], "completed");
    assert_eq!(stopped["output"], serde_json::json!({"status": "stopped"}));

    // Verify URL-encoded queries were sent
    let paths = seen_paths.lock().unwrap();
    assert!(paths.iter().any(|p| p.contains("q=ai%20harness") && p.contains("sort=latest")));
    assert!(paths.iter().any(|p| p.contains("q=rust%20statecharts")));

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn starness_mcp_stdio_and_serve_stateless_http_interoperate_with_invoke_mcp() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let tmp = std::env::temp_dir().join(format!(
        "starness_mcp_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).expect("create tmp dir");

    // 1. Worker statechart exposed BOTH via `starness serve` (`/mcp`) AND via `starness mcp --ephemeral`
    let worker_star = tmp.join("ticket_worker.star");
    std::fs::write(
        &worker_star,
        r#"
Ctx = record(
    title = field(str, ""),
    score = field(int, 0),
)
S = state_space("open", "triaged")

chart = machine(
    id = "ticket_worker",
    initial = S.open,
    context = Ctx(),
    states = {
        S.open: state(
            on = [
                transition(
                    event = "TRIAGE",
                    target = S.triaged,
                    assign = lambda ctx, ev: Ctx(
                        title = ev["title"],
                        score = ctx.score + ev["points"],
                    ),
                ),
            ],
        ),
        S.triaged: state(
            on = [
                transition(
                    event = "BOOST",
                    target = S.triaged,
                    assign = lambda ctx, ev: Ctx(
                        title = ctx.title,
                        score = ctx.score + ev["delta"],
                    ),
                ),
            ],
        ),
    },
)
"#,
    )
    .expect("write worker.star");

    // 2. Start `starness serve` on ephemeral port (`127.0.0.1:0`)
    let mut serve_child = Command::new(bin_path())
        .args(["serve", worker_star.to_str().unwrap(), "--bind", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn starness serve");

    let mut serve_stdout = BufReader::new(serve_child.stdout.take().unwrap());
    let mut banner = String::new();
    serve_stdout.read_line(&mut banner).expect("read serve banner");
    let base_url = banner
        .split("listening on ")
        .nth(1)
        .expect("banner should contain listening on URL")
        .trim()
        .to_owned();

    // 3. Caller `.star` machine invokes:
    //    - `starness serve` `/mcp` (stateless 2026-07-28 HTTP MCP, stateful via `instance_id`)
    //    - `starness serve` `/machines/ticket_worker/mcp` (`BOOST` on the same `instance_id`)
    //    - `starness mcp <worker.star> --ephemeral` (stdio MCP)
    let caller_star = tmp.join("caller.star");
    let bin_lit = serde_json::to_string(bin_path()).unwrap();
    let worker_lit = serde_json::to_string(worker_star.to_str().unwrap()).unwrap();
    let root_mcp_lit = serde_json::to_string(&format!("{base_url}/mcp")).unwrap();
    let machine_mcp_lit =
        serde_json::to_string(&format!("{base_url}/machines/ticket_worker/mcp")).unwrap();

    std::fs::write(
        &caller_star,
        format!(
            r#"
load("@starness/mcp", "invoke_mcp", "mcp_http_server", "mcp_stdio_server")

Ctx = record(
    http_score = field(int, 0),
    stdio_score = field(int, 0),
)
S = state_space("step1_http_triage", "step2_http_boost", "step3_stdio_ephemeral", "done", "failed")

http_root = mcp_http_server(id = "serve_root", url = {root_mcp_lit})
http_machine = mcp_http_server(id = "serve_machine", url = {machine_mcp_lit})
stdio_worker = mcp_stdio_server(
    id = "stdio_worker",
    command = {bin_lit},
    args = ["mcp", {worker_lit}, "--ephemeral"],
)

chart = machine(
    id = "mcp_caller",
    initial = S.step1_http_triage,
    context = Ctx(),
    states = {{
        S.step1_http_triage: state(
            invoke = invoke_mcp(
                server = http_root,
                tool = "TRIAGE",
                arguments = {{"instance_id": "t-42", "title": "Fix race", "points": 10}},
                on_done = outcome(target = S.step2_http_boost),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.step2_http_boost: state(
            invoke = invoke_mcp(
                server = http_machine,
                tool = "BOOST",
                arguments = {{"instance_id": "t-42", "delta": 5}},
                on_done = outcome(
                    target = S.step3_stdio_ephemeral,
                    assign = lambda ctx, ev: Ctx(
                        http_score = ev["output"]["data"]["context"]["score"],
                        stdio_score = ctx.stdio_score,
                    ),
                ),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.step3_stdio_ephemeral: state(
            invoke = invoke_mcp(
                server = stdio_worker,
                tool = "TRIAGE",
                arguments = {{"title": "One-shot", "points": 77}},
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: Ctx(
                        http_score = ctx.http_score,
                        stdio_score = ev["output"]["data"]["context"]["score"],
                    ),
                ),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    }},
)
"#
        ),
    )
    .expect("write caller.star");

    let run_out = Command::new(bin_path())
        .args(["run", caller_star.to_str().unwrap()])
        .output()
        .expect("run caller.star");

    let _ = serve_child.kill();
    let _ = serve_child.wait();

    let stdout = String::from_utf8_lossy(&run_out.stdout);
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_out.status.success(),
        "caller.star failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("done"),
        "expected caller to reach `done`, got:\n{stdout}"
    );
    assert!(
        stdout.contains("\"http_score\": 15") || stdout.contains("\"http_score\":15"),
        "expected stateful HTTP MCP score 10 + 5 = 15 in:\n{stdout}"
    );
    assert!(
        stdout.contains("\"stdio_score\": 77") || stdout.contains("\"stdio_score\":77"),
        "expected ephemeral stdio MCP score = 77 in:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn coding_harness_02_decide_gate_allows_safe_bash_and_returns_stdout() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    // 1. Mock OpenAI LLM server (turn 1 emits `bash` tool call; turn 2 verifies real stdout)
    let llm_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock llm");
    let llm_port = llm_listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut s1, _)) = llm_listener.accept() {
            let mut buf = [0_u8; 16384];
            let _ = s1.read(&mut buf);
            let f1 = serde_json::json!({
                "id": "chatcmpl-02-1",
                "model": "gpt-6-luna",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_02_bash_1",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"echo starness_02_ok\"}"
                            }
                        }]
                    }
                }]
            });
            let f2 = serde_json::json!({
                "id": "chatcmpl-02-1",
                "model": "gpt-6-luna",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
            });
            let sse = format!("data: {f1}\n\ndata: {f2}\n\ndata: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = s1.write_all(resp.as_bytes());
        }

        if let Ok((mut s2, _)) = llm_listener.accept() {
            let mut buf = [0_u8; 16384];
            let n2 = s2.read(&mut buf).unwrap_or(0);
            let req2 = String::from_utf8_lossy(&buf[..n2]);
            assert!(
                req2.contains("call_02_bash_1") && req2.contains("starness_02_ok"),
                "expected real bash stdout `starness_02_ok` in turn 2 LLM request:\n{req2}"
            );
            let f1 = serde_json::json!({
                "id": "chatcmpl-02-2",
                "model": "gpt-6-luna",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "content": "Bash returned starness_02_ok." },
                    "finish_reason": "stop"
                }]
            });
            let sse = format!("data: {f1}\n\ndata: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = s2.write_all(resp.as_bytes());
        }
    });

    // 2. Mock OpenAI Decisions server returning high-confidence ALLOW + non-destructive
    let decide_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock decide");
    let decide_port = decide_listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = decide_listener.accept() {
            let mut buf = [0_u8; 16384];
            let _ = s.read(&mut buf);
            let body = serde_json::json!({
                "id": "dec_02_1",
                "model": "gpt-6-luna",
                "answers": [
                    {
                        "name": "action",
                        "type": "choice",
                        "choice": "ALLOW",
                        "confidence": 0.97,
                        "probabilities": [
                            { "value": "ALLOW", "probability": 0.97 },
                            { "value": "ASK_HUMAN", "probability": 0.02 },
                            { "value": "DENY", "probability": 0.01 }
                        ]
                    },
                    {
                        "name": "destructive",
                        "type": "predicate",
                        "probability": 0.01
                    }
                ]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let ctx_patch = serde_json::json!({
        "model": "openai::gpt-6-luna",
        "llm_endpoint": format!("http://127.0.0.1:{llm_port}/v1"),
        "decision_endpoint": format!("http://127.0.0.1:{decide_port}/v1/decisions"),
    })
    .to_string();

    let mut child = Command::new(bin_path())
        .arg("run")
        .arg(workspace_file("examples/02_coding_harness.star"))
        .arg("--context")
        .arg(&ctx_patch)
        .arg("--events-stdin")
        .arg("--trace")
        .arg("-")
        .env("OPENAI_API_KEY", "sk-test-02-harness")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn 02_coding_harness");

    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, r#"{{"type":"PROMPT","text":"echo hello"}}"#).unwrap();
        writeln!(stdin, "sleep:500").unwrap();
        writeln!(stdin, r#"{{"type":"EXIT"}}"#).unwrap();
        stdin.flush().unwrap();
    }

    let out = child.wait_with_output().expect("wait 02_coding_harness");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "02_coding_harness failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Bash returned starness_02_ok."),
        "expected LLM final reply with bash stdout in trace:\n{stdout}"
    );
    assert!(
        stdout.contains("\"last_decision\":\"ALLOW\""),
        "expected @starness/decide ALLOW recorded in context:\n{stdout}"
    );
    assert!(
        stdout.contains("\"tool_runs\":1"),
        "expected tool_runs == 1 in context:\n{stdout}"
    );
}

#[test]
fn serve_instance_file_upload_sanitizes_name_infers_mime_and_cleans_up_on_purge() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::Stdio;

    let probe = TcpListener::bind("127.0.0.1:0").expect("probe port");
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let db_path = std::env::temp_dir().join(format!(
        "starness_upload_e2e_{}_{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));

    let mut child = Command::new(bin_path())
        .arg("serve")
        .arg(workspace_file("examples/01_chat_harness.star"))
        .arg("--ui")
        .arg(workspace_file("examples/01_chat_harness.ui.json"))
        .arg("--bind")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--db")
        .arg(&db_path)
        .arg("--allow-purge")
        .env("OPENAI_API_KEY", "sk-test-upload")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn starness serve");

    let raw_http = |req_bytes: &[u8]| -> (u16, String) {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect serve");
        stream.write_all(req_bytes).unwrap();
        stream.flush().unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let resp_str = String::from_utf8_lossy(&resp).into_owned();
        let status: u16 = resp_str
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let body = resp_str
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    };

    // Wait for server health
    let mut ready = false;
    for _ in 0..40 {
        if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(ready, "starness serve did not bind on port {port}");

    // 1. Create an instance
    let create_req = format!(
        "POST /machines/chat_harness/instances HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    let (create_status, create_body) = raw_http(create_req.as_bytes());
    assert_eq!(create_status, 201, "create failed: {create_body}");
    let created: serde_json::Value = serde_json::from_str(&create_body).unwrap();
    let inst_id = created["id"].as_str().expect("instance id").to_owned();

    // 2. Upload binary PNG with path-traversal X-Filename and generic Content-Type
    let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-payload";
    let upload_head = format!(
        "POST /machines/chat_harness/instances/{inst_id}/files HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Filename: ../../evil/my%20photo.png\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        png_bytes.len()
    );
    let mut upload_req = upload_head.into_bytes();
    upload_req.extend_from_slice(png_bytes);
    let (up_status, up_body) = raw_http(&upload_req);
    assert_eq!(up_status, 201, "upload failed: {up_body}");
    let up_json: serde_json::Value = serde_json::from_str(&up_body).unwrap();
    assert_eq!(up_json["name"], "my photo.png");
    assert_eq!(up_json["mime"], "image/png");
    assert_eq!(up_json["size"], png_bytes.len() as u64);
    assert!(
        up_json.get("path").is_none(),
        "Option A omits BlobRef.path over HTTP: {up_json}"
    );
    let blob_id = up_json["blob_id"].as_str().expect("blob_id").to_owned();
    let blob_root = starness_runtime::default_blob_root_for_db(db_path.to_str().unwrap());
    let saved_path = blob_root.join("chat_harness").join(&inst_id).join(&blob_id);
    assert!(saved_path.is_file(), "uploaded object missing at {}", saved_path.display());
    assert_eq!(std::fs::read(&saved_path).unwrap(), png_bytes);

    // 3. Enforce cancel-before-purge (`409` on live instance -> cancel -> `200` purge)
    let live_purge_req = format!(
        "DELETE /machines/chat_harness/instances/{inst_id}?purge=true HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    let (live_del_status, _) = raw_http(live_purge_req.as_bytes());
    assert_eq!(live_del_status, 409, "live instance purge must return 409");
    assert!(saved_path.is_file(), "blob must stay intact after rejected purge");

    let cancel_req = format!(
        "DELETE /machines/chat_harness/instances/{inst_id} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    let (cancel_status, cancel_body) = raw_http(cancel_req.as_bytes());
    assert_eq!(cancel_status, 200, "cancel failed: {cancel_body}");

    let del_req = format!(
        "DELETE /machines/chat_harness/instances/{inst_id}?purge=true HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    let (del_status, del_body) = raw_http(del_req.as_bytes());
    assert_eq!(del_status, 200, "purge failed: {del_body}");
    assert!(
        !saved_path.exists(),
        "expected uploaded object {} to be removed on purge",
        saved_path.display()
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(format!("{}-wal", db_path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", db_path.display()));
    let _ = std::fs::remove_dir_all(&blob_root);
}

#[test]
fn test_examples_suites_pass_with_json_report_and_filter() {
    let out = Command::new(bin_path())
        .arg("test")
        .arg(workspace_file("examples"))
        .arg("--json")
        .output()
        .expect("run starness test examples --json");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let report: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON report");
    assert_eq!(report["failed"], 0, "expected 0 failures:\n{stdout}");
    assert_eq!(report["passed"], 22, "expected 22 passing scenarios:\n{stdout}");
    assert_eq!(report["suites"].as_array().unwrap().len(), 8);

    // Also verify `--filter` narrows execution cleanly
    let filtered = Command::new(bin_path())
        .arg("test")
        .arg(workspace_file("examples/04_coding_review_acp_test.star"))
        .arg("--filter")
        .arg("missing_required")
        .arg("--json")
        .output()
        .expect("run starness test --filter");
    assert!(filtered.status.success());
    let f_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&filtered.stdout)).unwrap();
    assert_eq!(f_json["passed"], 1);
    assert_eq!(f_json["failed"], 0);
}

#[test]
fn inspect_subcommand_emits_human_and_json_metadata_with_diagram() {
    let example = workspace_file("examples/02_coding_harness.star");
    let mock_kc = std::env::temp_dir().join(format!(
        "starness_inspect_mock_kc_{}.json",
        std::process::id()
    ));

    // 1. Human-readable summary
    let human = Command::new(bin_path())
        .args(["inspect"])
        .arg(&example)
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_kc)
        .output()
        .expect("run starness inspect");
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    let human_stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        human.status.success(),
        "stdout:\n{human_stdout}\nstderr:\n{human_stderr}"
    );
    assert!(human_stdout.contains("Machine: coding_harness"));
    assert!(human_stdout.contains("HITL: yes"));
    assert!(human_stdout.contains("OPENAI_API_KEY"));

    // 2. Machine-readable JSON (with Mermaid diagram by default)
    let json_out = Command::new(bin_path())
        .args(["inspect", "--json"])
        .arg(&example)
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_kc)
        .output()
        .expect("run starness inspect --json");
    let json_stdout = String::from_utf8_lossy(&json_out.stdout);
    assert!(
        json_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_str(&json_stdout).expect("valid JSON");
    assert_eq!(parsed["id"], "coding_harness");
    assert_eq!(parsed["initial"], "gather_input");
    assert_eq!(parsed["has_human_in_the_loop"], true);
    assert!(
        parsed["mermaid"]
            .as_str()
            .is_some_and(|m| m.contains("stateDiagram-v2")),
        "expected mermaid diagram in JSON:\n{json_stdout}"
    );
    assert!(parsed["context_schema"]["properties"]["model"].is_object());

    // 3. `--no-diagram` omits `mermaid`
    let no_diag = Command::new(bin_path())
        .args(["inspect", "--json", "--no-diagram"])
        .arg(&example)
        .output()
        .expect("run starness inspect --json --no-diagram");
    assert!(no_diag.status.success());
    let no_diag_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&no_diag.stdout)).unwrap();
    assert!(no_diag_json.get("mermaid").is_none());
}

#[test]
fn pull_subcommand_lists_fetches_verifies_and_protects_overwrites() {
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("starness_pull_e2e_{}_{uniq}", std::process::id()));
    let repo = root.join("remote_repo");
    let dest = root.join("pulled_demo");
    std::fs::create_dir_all(repo.join("catalog/ops")).unwrap();

    std::fs::write(
        repo.join("catalog/ops/hello.star"),
        r#"
load("@starness/secrets", "secret")
load("@starness/exec", "exec_spec", "invoke_cmd")

Ctx = record(greeting = field(str, "hi"))
S = state_space("run", "done", "failed")

chart: StateChart = statechart(
    id = "hello_demo",
    initial = S.run,
    context = Ctx(),
    states = {
        S.run: state(
            invoke = invoke_cmd(
                cmd = lambda ctx: exec_spec(cmd = ["echo", ctx.greeting], env = {"API_KEY": secret("DEMO_TOKEN")}),
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("catalog/ops/hello_test.star"),
        r#"
load("hello.star", "S", "chart")
load("@starness/test", "assert_terminal", "scenario", "stub_cmd", "suite")
tests = suite(
    machine = chart,
    stubs = [stub_cmd(S.run, stdout = "hi")],
    scenarios = [scenario(name = "ok", expect = [assert_terminal(S.done)])],
)
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("starness.catalog.json"),
        r#"{
  "schema_version": 1,
  "repo": "github.com/example/demo",
  "ref": "main",
  "workflows": [
    {
      "id": "ops/hello",
      "slug": "hello",
      "category": "ops",
      "title": "Hello Demo",
      "description": "Minimal echo demo workflow",
      "pull": "github.com/example/demo/catalog/ops/hello",
      "lines": 22,
      "tags": ["ops", "exec"],
      "test_scenarios": 1
    }
  ]
}"#,
    )
    .unwrap();

    // Initialize local git repo with one commit
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@starness.dev"][..],
        &["config", "user.name", "Starness Test"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "init"][..],
    ] {
        let st = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .expect("run git");
        assert!(st.success(), "git {args:?} failed");
    }

    let file_url = format!("file://{}", repo.display());

    // 1. `starness pull --list file://<repo> --json`
    let list_out = Command::new(bin_path())
        .args(["pull", "--list", &file_url, "--json"])
        .output()
        .expect("run starness pull --list");
    assert!(
        list_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let listed: serde_json::Value =
        serde_json::from_slice(&list_out.stdout).expect("valid list JSON");
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], "ops/hello");

    // 2. `starness pull file://<repo>#catalog/ops/hello --dir <dest>`
    let pull_target = format!("{file_url}#catalog/ops/hello");
    let pull_out = Command::new(bin_path())
        .args(["pull", &pull_target, "--dir", dest.to_str().unwrap()])
        .output()
        .expect("run starness pull");
    let pull_stdout = String::from_utf8_lossy(&pull_out.stdout);
    let pull_stderr = String::from_utf8_lossy(&pull_out.stderr);
    assert!(
        pull_out.status.success(),
        "stdout:\n{pull_stdout}\nstderr:\n{pull_stderr}"
    );
    assert!(dest.join("hello.star").is_file());
    assert!(dest.join("hello_test.star").is_file());
    assert!(pull_stdout.contains("hello_demo"), "stdout:\n{pull_stdout}");
    assert!(pull_stdout.contains("DEMO_TOKEN"), "stdout:\n{pull_stdout}");

    // 3. Second pull without `--force` fails to protect existing files
    let overwrite_fail = Command::new(bin_path())
        .args(["pull", &pull_target, "--dir", dest.to_str().unwrap()])
        .output()
        .expect("run duplicate pull");
    assert!(!overwrite_fail.status.success());
    assert!(
        String::from_utf8_lossy(&overwrite_fail.stderr).contains("already exists"),
        "expected already exists error"
    );

    // 4. With `--force` succeeds
    let overwrite_ok = Command::new(bin_path())
        .args(["pull", &pull_target, "--dir", dest.to_str().unwrap(), "--force"])
        .output()
        .expect("run forced pull");
    assert!(overwrite_ok.status.success());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn check_validates_decision_and_llm_models_statically() {
    let dir = std::env::temp_dir().join(format!(
        "starness_model_check_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Literal chat model passed to openai_decision -> ERROR
    let bad_decide = dir.join("bad_decide.star");
    std::fs::write(
        &bad_decide,
        r#"
load("@starness/decide", "invoke_decision", "noul", "openai_decision")
S = state_space("asking", "done")
chart = machine(
    id = "bad_decide",
    initial = S.asking,
    states = {
        S.asking: state(
            invoke = invoke_decision(
                provider = openai_decision(model = "gpt-5.4-mini"),
                evidence = "hi",
                questions = {"ok": noul("ok?")},
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();

    let out = Command::new(bin_path())
        .args(["check", bad_decide.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "chat model in openai_decision must fail check");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("gpt-5.4-mini") && stderr.contains("gpt-6-luna"),
        "expected supported model hint in stderr:\n{stderr}"
    );

    // 2. Custom endpoint bypasses hosted check -> OK
    let custom_ep = dir.join("custom_ep.star");
    std::fs::write(
        &custom_ep,
        r#"
load("@starness/decide", "invoke_decision", "noul", "openai_decision")
S = state_space("asking", "done")
chart = machine(
    id = "custom_ep",
    initial = S.asking,
    states = {
        S.asking: state(
            invoke = invoke_decision(
                provider = openai_decision(model = "gpt-5.4-mini", endpoint = "http://127.0.0.1:9999/v1/decisions"),
                evidence = "hi",
                questions = {"ok": noul("ok?")},
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();
    let out_ep = Command::new(bin_path())
        .args(["check", custom_ep.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out_ep.status.success(),
        "custom endpoint must bypass hosted check:\n{}",
        String::from_utf8_lossy(&out_ep.stderr)
    );

    // 3. Default openai_decision() and model = None -> OK
    let default_decide = dir.join("default_decide.star");
    std::fs::write(
        &default_decide,
        r#"
load("@starness/decide", "invoke_decision", "noul", "openai_decision")
S = state_space("asking", "done")
_p = openai_decision(model = None)
chart = machine(
    id = "default_decide",
    initial = S.asking,
    states = {
        S.asking: state(
            invoke = invoke_decision(
                provider = openai_decision(),
                evidence = "hi",
                questions = {"ok": noul("ok?")},
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();
    let out_def = Command::new(bin_path())
        .args(["check", default_decide.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out_def.status.success(),
        "default openai_decision() must pass:\n{}",
        String::from_utf8_lossy(&out_def.stderr)
    );

    // 4. Pure decision model passed to invoke_llm -> ERROR
    let bad_llm = dir.join("bad_llm.star");
    std::fs::write(
        &bad_llm,
        r#"
load("@starness/llm", "invoke_llm")
S = state_space("asking", "done")
chart = machine(
    id = "bad_llm",
    initial = S.asking,
    states = {
        S.asking: state(
            invoke = invoke_llm(
                model = "typesafe/jev-1.14",
                prompt = "hi",
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();
    let out_llm = Command::new(bin_path())
        .args(["check", bad_llm.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out_llm.status.success(), "decision model in invoke_llm must fail check");
    let stderr_llm = String::from_utf8_lossy(&out_llm.stderr);
    assert!(
        stderr_llm.contains("typesafe/jev-1.14") && stderr_llm.contains("decision"),
        "expected decision type error in stderr:\n{stderr_llm}"
    );

    // 5. Unknown future model -> WARN (exit 0)
    let unknown_decide = dir.join("unknown_decide.star");
    std::fs::write(
        &unknown_decide,
        r#"
load("@starness/decide", "invoke_decision", "noul", "openai_decision")
S = state_space("asking", "done")
chart = machine(
    id = "unknown_decide",
    initial = S.asking,
    states = {
        S.asking: state(
            invoke = invoke_decision(
                provider = openai_decision(model = "gpt-99-future-decision"),
                evidence = "hi",
                questions = {"ok": noul("ok?")},
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();
    let out_unk = Command::new(bin_path())
        .args(["check", unknown_decide.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_unk.status.success(), "unknown future model should warn, not fail");
    assert!(
        String::from_utf8_lossy(&out_unk.stderr).contains("WARN"),
        "expected WARN on unknown model"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn models_cli_lists_and_shows_chat_and_decision_models() {
    let list_out = Command::new(bin_path())
        .args(["models", "list", "--type", "decision", "--json"])
        .output()
        .expect("run starness models list");
    assert!(
        list_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let rows: serde_json::Value =
        serde_json::from_slice(&list_out.stdout).expect("valid JSON from models list");
    let arr = rows.as_array().expect("JSON array");
    assert!(!arr.is_empty(), "expected decision models");
    assert!(
        arr.iter()
            .any(|r| r["provider"] == "openai" && r["model"] == "gpt-6-luna"),
        "expected openai/gpt-6-luna in models list --type decision"
    );

    let show_out = Command::new(bin_path())
        .args(["models", "show", "gpt-6-luna", "--provider", "openai", "--json"])
        .output()
        .expect("run starness models show");
    assert!(
        show_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let show_rows: serde_json::Value =
        serde_json::from_slice(&show_out.stdout).expect("valid JSON from models show");
    assert_eq!(show_rows[0]["provider"], "openai");
    assert_eq!(show_rows[0]["model"], "gpt-6-luna");
    assert_eq!(show_rows[0]["supports_decisions"], true);
}

#[test]
fn check_renders_spanned_ir_diagnostics_and_respects_color_env_policy() {
    let tmp_bad = std::env::temp_dir().join("starness_spanned_diag_cli_test.star");
    std::fs::write(
        &tmp_bad,
        r#"load("@starness/secrets", "secret")
S = state_space("idle", "complete", "compelte", "orphan")

chart = statechart(
    id = "broken_spanned",
    initial = S.idle,
    context = {
        "api_key": secret("API_KEY"),
    },
    states = {
        S.idle: state(
            on = [
                transition(event = "DONE", target = S.compelte),
            ],
        ),
        S.complete: final_state(),
        S.orphan: state(),
    },
)
"#,
    )
    .expect("write invalid star file");

    // 1. Piped output stays clean plain text with Rust-style spanned diagnostics.
    let plain_bad = Command::new(bin_path())
        .args(["check", tmp_bad.to_str().unwrap()])
        .env_remove("CLICOLOR_FORCE")
        .env_remove("NO_COLOR")
        .output()
        .expect("run plain check");
    assert!(!plain_bad.status.success());
    let plain_err = String::from_utf8_lossy(&plain_bad.stderr);
    assert!(!plain_err.contains("\x1b["), "piped output must stay plain:\n{plain_err}");
    assert!(plain_err.contains("error[secret-taint]:"), "{plain_err}");
    assert!(plain_err.contains("error[unknown-target]:"), "{plain_err}");
    assert!(plain_err.contains("error[unreachable-state]:"), "{plain_err}");
    assert!(plain_err.contains("--> "), "{plain_err}");
    assert!(plain_err.contains(":8:"), "secret span line expected:\n{plain_err}");
    assert!(plain_err.contains(":13:"), "transition span line expected:\n{plain_err}");
    assert!(plain_err.contains(":17:"), "unreachable state span line expected:\n{plain_err}");
    assert!(plain_err.contains("^^^"), "{plain_err}");
    assert!(plain_err.contains("= help: did you mean `complete`?"), "{plain_err}");

    // 2. CLICOLOR_FORCE=1 enables ANSI colors even when piped.
    let forced_bad = Command::new(bin_path())
        .args(["check", tmp_bad.to_str().unwrap()])
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .output()
        .expect("run forced color check");
    let _ = std::fs::remove_file(&tmp_bad);
    assert!(!forced_bad.status.success());
    let forced_err = String::from_utf8_lossy(&forced_bad.stderr);
    assert!(
        forced_err.contains("\x1b["),
        "CLICOLOR_FORCE=1 should emit ANSI colors:\n{forced_err}"
    );
    assert!(forced_err.contains("unknown-target"), "{forced_err}");

    // 3. NO_COLOR overrides CLICOLOR_FORCE=1 on passing `starness check` & `starness test`.
    let order_star = workspace_file("tests/fixtures/order_workflow.star");
    let no_color_ok = Command::new(bin_path())
        .args(["check", order_star.to_str().unwrap()])
        .env("CLICOLOR_FORCE", "1")
        .env("NO_COLOR", "1")
        .output()
        .expect("run NO_COLOR check");
    assert!(no_color_ok.status.success());
    let no_color_out = String::from_utf8_lossy(&no_color_ok.stdout);
    assert!(!no_color_out.contains("\x1b["), "NO_COLOR must suppress ANSI:\n{no_color_out}");
    assert!(no_color_out.contains("states"), "{no_color_out}");
    assert!(no_color_out.contains("transitions"), "{no_color_out}");
    assert!(no_color_out.contains("reachability & Harel ok"), "{no_color_out}");
    assert!(no_color_out.contains("secrets: context isolation ok"), "{no_color_out}");
    assert!(no_color_out.contains("$0 spent"), "{no_color_out}");

    // 4. CLICOLOR_FORCE=1 emits ANSI colors on passing `starness check` and `starness test`.
    let color_ok = Command::new(bin_path())
        .args(["check", order_star.to_str().unwrap()])
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .output()
        .expect("run color check");
    assert!(color_ok.status.success());
    let color_out = String::from_utf8_lossy(&color_ok.stdout);
    assert!(color_out.contains("\x1b["), "{color_out}");

    let test_file = workspace_file("examples/01_chat_harness_test.star");
    let test_plain = Command::new(bin_path())
        .args(["test", test_file.to_str().unwrap()])
        .env_remove("CLICOLOR_FORCE")
        .env_remove("NO_COLOR")
        .output()
        .expect("run plain test");
    assert!(test_plain.status.success());
    let test_plain_out = String::from_utf8_lossy(&test_plain.stdout);
    assert!(!test_plain_out.contains("\x1b["), "{test_plain_out}");
    assert!(test_plain_out.contains("SUITE"), "{test_plain_out}");
    assert!(test_plain_out.contains("PASS"), "{test_plain_out}");
    assert!(test_plain_out.contains("Summary:"), "{test_plain_out}");

    let test_color = Command::new(bin_path())
        .args(["test", test_file.to_str().unwrap()])
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .output()
        .expect("run color test");
    assert!(test_color.status.success());
    let test_color_out = String::from_utf8_lossy(&test_color.stdout);
    assert!(test_color_out.contains("\x1b[1;36mSUITE\x1b[0m"), "{test_color_out}");
    assert!(test_color_out.contains("\x1b[1;32mPASS\x1b[0m"), "{test_color_out}");
    assert!(test_color_out.contains("\x1b[1mSummary:\x1b[0m"), "{test_color_out}");
}

fn make_cli_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "{prefix}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn run_typed_input_initializer_happy_invalid_and_secret_marker() {
    let dir = make_cli_temp_dir("starness_cli_typed_input");
    let chart_path = dir.join("typed_input.star");
    std::fs::write(
        &chart_path,
        r#"
ReqIn = record(target = str, retries = int, tag = field(str, "default"))
WorkCtx = record(label = str, attempts = int)
WorkOut = record(summary = str, total_attempts = int)
S = state_space("working", "done")

chart = statechart(
    id = "typed_input_cli",
    initial = S.working,
    input = ReqIn,
    context = lambda inp: WorkCtx(label = inp.tag + ":" + inp.target, attempts = inp.retries),
    states = {
        S.working: state(
            always = outcome(target = S.done),
        ),
        S.done: final_state(
            output = lambda ctx: WorkOut(summary = ctx.label, total_attempts = ctx.attempts),
        ),
    },
)
"#,
    )
    .expect("write typed input chart");

    // 1. Happy path with `--context` JSON runs `context = lambda inp: ...` and reaches final state/output.
    let ok = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--context")
        .arg(r#"{"target":"billing","retries":3}"#)
        .output()
        .expect("run typed input happy path");
    let ok_stdout = String::from_utf8_lossy(&ok.stdout);
    let ok_stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(
        ok.status.success(),
        "happy path failed\nstdout:\n{ok_stdout}\nstderr:\n{ok_stderr}"
    );
    assert!(ok_stdout.contains("done=true"), "stdout:\n{ok_stdout}");
    assert!(
        ok_stdout.contains("default:billing"),
        "expected initialized context label in stdout:\n{ok_stdout}"
    );
    assert!(
        ok_stdout.contains("\"total_attempts\": 3") || ok_stdout.contains("\"total_attempts\":3"),
        "expected final output total_attempts in stdout:\n{ok_stdout}"
    );

    // 2a. Invalid input: wrong type for `retries`.
    let wrong_type = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--context")
        .arg(r#"{"target":"billing","retries":"not_an_int"}"#)
        .output()
        .expect("run typed input wrong type");
    assert!(
        !wrong_type.status.success(),
        "wrong type must exit non-zero, stdout:\n{}",
        String::from_utf8_lossy(&wrong_type.stdout)
    );
    let wrong_type_err = String::from_utf8_lossy(&wrong_type.stderr);
    assert!(
        wrong_type_err.contains("retries") && wrong_type_err.contains("int"),
        "expected typed diagnostic mentioning `retries` and `int`, got:\n{wrong_type_err}"
    );

    // 2b. Invalid input: missing required field `target`.
    let missing_req = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--context")
        .arg(r#"{"retries":2}"#)
        .output()
        .expect("run typed input missing required field");
    assert!(
        !missing_req.status.success(),
        "missing required field must exit non-zero, stdout:\n{}",
        String::from_utf8_lossy(&missing_req.stdout)
    );
    let missing_req_err = String::from_utf8_lossy(&missing_req.stderr);
    assert!(
        missing_req_err.contains("target") && missing_req_err.contains("invalid launch input"),
        "expected diagnostic mentioning missing `target`, got:\n{missing_req_err}"
    );

    // 3. Secret marker in `--context` is rejected cleanly.
    let secret_marker = Command::new(bin_path())
        .arg("run")
        .arg(&chart_path)
        .arg("--context")
        .arg(r#"{"target":{"$starness_secret":{"name":"API_KEY","source":"env","service":"starness"}},"retries":1}"#)
        .output()
        .expect("run typed input with secret marker");
    assert!(
        !secret_marker.status.success(),
        "secret marker in --context must exit non-zero, stdout:\n{}",
        String::from_utf8_lossy(&secret_marker.stdout)
    );
    let secret_err = String::from_utf8_lossy(&secret_marker.stderr);
    assert!(
        secret_err.to_lowercase().contains("secret"),
        "expected secret rejection diagnostic, got:\n{secret_err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn serve_sqlite_usage_restart_rehydration_and_cancel_lifecycle() {
    use std::io::BufReader;
    use std::process::Stdio;

    let dir = make_cli_temp_dir("starness_cli_serve_lifecycle");
    let chart_path = dir.join("lifecycle.star");
    let db_path = dir.join("state.db");
    std::fs::write(
        &chart_path,
        r#"
Ctx = record(label = field(str, ""))
S = state_space("waiting", "completed")
chart = statechart(
    id = "lifecycle_wf",
    initial = S.waiting,
    context = Ctx(),
    states = {
        S.waiting: state(
            on = [transition(event = "COMPLETE", target = S.completed)],
        ),
        S.completed: final_state(output = {"ok": True}),
    },
)
"#,
    )
    .expect("write lifecycle chart");

    // --- Process 1 ---
    let mut server1 = Command::new(bin_path())
        .args(["serve"])
        .arg(&chart_path)
        .args(["--bind", "127.0.0.1:0", "--db"])
        .arg(&db_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server1");
    let mut r1 = BufReader::new(server1.stdout.take().unwrap());
    let addr1 = read_bound_addr(&mut r1);

    let (code, body) = http_call(
        &addr1,
        "POST",
        "/machines/lifecycle_wf/instances",
        Some(r#"{"id":"inst-rehydrate","context":{"label":"v1"}}"#),
    );
    assert_eq!(code, 201, "create inst-rehydrate failed: {body}");
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(created["status"], "waiting");

    // Query usage before restart.
    let (usage_code1, usage_body1) = http_call(
        &addr1,
        "GET",
        "/machines/lifecycle_wf/instances/inst-rehydrate/usage",
        None,
    );
    assert_eq!(usage_code1, 200, "usage before restart: {usage_body1}");
    let usage1: serde_json::Value = serde_json::from_str(&usage_body1).unwrap();
    assert_eq!(usage1["totals"]["calls"], 0);

    // Note: `starness serve` currently passes `shutdown: None` in `bins/starness-cli/src/main.rs`
    // with no SIGTERM handler wired, so match `serve_rehydrates_in_flight_instances_from_sqlite_db_file_across_restart`.
    let _ = server1.kill();
    let _ = server1.wait();

    // --- Process 2: restart against same SQLite DB ---
    let mut server2 = Command::new(bin_path())
        .args(["serve"])
        .arg(&chart_path)
        .args(["--bind", "127.0.0.1:0", "--db"])
        .arg(&db_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server2");
    let mut r2 = BufReader::new(server2.stdout.take().unwrap());
    let addr2 = read_bound_addr(&mut r2);

    // Verify instance rehydrated (not overwritten as `cancelled`).
    let (get_code, get_body) = http_call(
        &addr2,
        "GET",
        "/machines/lifecycle_wf/instances/inst-rehydrate",
        None,
    );
    assert_eq!(get_code, 200, "get after restart: {get_body}");
    let rehydrated: serde_json::Value = serde_json::from_str(&get_body).unwrap();
    assert_eq!(
        rehydrated["status"], "waiting",
        "in-flight instance must rehydrate as waiting, not cancelled: {rehydrated}"
    );
    assert_eq!(rehydrated["context"]["label"], "v1");

    // Usage works after restart.
    let (usage_code2, usage_body2) = http_call(
        &addr2,
        "GET",
        "/machines/lifecycle_wf/instances/inst-rehydrate/usage",
        None,
    );
    assert_eq!(usage_code2, 200, "usage after restart: {usage_body2}");
    let usage2: serde_json::Value = serde_json::from_str(&usage_body2).unwrap();
    assert_eq!(usage2["totals"]["calls"], 0);

    // Complete the rehydrated instance and verify usage still works after completion.
    let (done_code, done_body) = http_call(
        &addr2,
        "POST",
        "/machines/lifecycle_wf/instances/inst-rehydrate/events/COMPLETE",
        None,
    );
    assert_eq!(done_code, 200, "complete event: {done_body}");
    let done_json: serde_json::Value = serde_json::from_str(&done_body).unwrap();
    assert_eq!(done_json["status"], "completed");

    let (usage_code3, usage_body3) = http_call(
        &addr2,
        "GET",
        "/machines/lifecycle_wf/instances/inst-rehydrate/usage",
        None,
    );
    assert_eq!(usage_code3, 200, "usage after completion: {usage_body3}");
    let usage3: serde_json::Value = serde_json::from_str(&usage_body3).unwrap();
    assert_eq!(usage3["totals"]["calls"], 0);

    // Create a second active instance and explicitly cancel via `POST .../cancel`.
    let (c_create_code, c_create_body) = http_call(
        &addr2,
        "POST",
        "/machines/lifecycle_wf/instances",
        Some(r#"{"id":"inst-cancel","context":{"label":"to-cancel"}}"#),
    );
    assert_eq!(c_create_code, 201, "create inst-cancel: {c_create_body}");

    let (cancel_code, cancel_body) = http_call(
        &addr2,
        "POST",
        "/machines/lifecycle_wf/instances/inst-cancel/cancel",
        None,
    );
    assert_eq!(cancel_code, 200, "cancel inst-cancel: {cancel_body}");
    let cancelled: serde_json::Value = serde_json::from_str(&cancel_body).unwrap();
    assert_eq!(cancelled["status"], "cancelled");

    let (check_code, check_body) = http_call(
        &addr2,
        "GET",
        "/machines/lifecycle_wf/instances/inst-cancel",
        None,
    );
    assert_eq!(check_code, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&check_body).unwrap()["status"],
        "cancelled"
    );

    let _ = server2.kill();
    let _ = server2.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_subprocess_multi_turn_state_persists_cancel_and_eof_clean_exit() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = make_cli_temp_dir("starness_cli_acp_multiturn");
    let chart_path = dir.join("duplex_agent.star");
    std::fs::write(
        &chart_path,
        r#"
Ctx = record(
    turns = field(int, 0),
    history = field(str, ""),
    result = field(str, ""),
)
S = state_space("ready", "waiting", "done")

def handle_prompt(ctx: Ctx, ev: dict) -> Ctx:
    text = ev["text"]
    next_turns = ctx.turns + 1
    next_hist = text if ctx.history == "" else ctx.history + ";" + text
    return update(ctx, turns = next_turns, history = next_hist, result = str(next_turns) + ":" + next_hist)

chart = statechart(
    id = "cli_duplex_agent",
    initial = S.ready,
    context = Ctx(),
    states = {
        S.ready: state(
            on = [
                transition(
                    event = "PROMPT",
                    guard = lambda _ctx, ev: ev["text"] == "slow",
                    target = S.waiting,
                ),
                transition(event = "PROMPT", target = S.ready, assign = handle_prompt),
                transition(event = "CLOSE", target = S.done),
            ],
        ),
        S.waiting: state(
            after = [after(delay = 30000, target = S.ready)],
        ),
        S.done: final_state(),
    },
)
"#,
    )
    .expect("write acp fixture");

    let mut child = Command::new(bin_path())
        .args(["acp"])
        .arg(&chart_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn starness acp");

    let mut stdin = child.stdin.take().expect("stdin pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let (tx, rx) = mpsc::channel::<String>();
    let reader_thread = std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let send_msg = |w: &mut std::process::ChildStdin, msg: serde_json::Value| {
        writeln!(w, "{}", serde_json::to_string(&msg).unwrap()).expect("write jsonrpc");
        w.flush().expect("flush jsonrpc");
    };
    let recv_until_id = |rx: &mpsc::Receiver<String>, want_id: i64| -> (Vec<String>, serde_json::Value) {
        let mut chunks = Vec::new();
        loop {
            let line = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("timed out waiting for ACP JSON-RPC response");
            let msg: serde_json::Value = serde_json::from_str(&line).expect("valid JSON-RPC line");
            if msg.get("id").and_then(serde_json::Value::as_i64) == Some(want_id) {
                return (chunks, msg);
            }
            if msg.get("method").and_then(serde_json::Value::as_str) == Some("session/update")
                && let Some(text) = msg
                    .pointer("/params/update/content/text")
                    .and_then(serde_json::Value::as_str)
            {
                chunks.push(text.to_owned());
            }
        }
    };

    // 1. initialize
    send_msg(
        &mut stdin,
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
    );
    let (_, init_resp) = recv_until_id(&rx, 1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "cli_duplex_agent");

    // 2. session/new
    send_msg(
        &mut stdin,
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "."}}),
    );
    let (_, new_resp) = recv_until_id(&rx, 2);
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // 3. session/prompt turn 1
    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "alpha"}]}
        }),
    );
    let (chunks1, resp1) = recv_until_id(&rx, 3);
    assert_eq!(resp1["result"]["stopReason"], "end_turn");
    assert!(
        chunks1.iter().any(|c| c.contains("1:alpha")),
        "expected turn 1 state in chunks: {chunks1:?}"
    );

    // 4. session/prompt turn 2 proves live actor state persists across turns
    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/prompt",
            "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "beta"}]}
        }),
    );
    let (chunks2, resp2) = recv_until_id(&rx, 4);
    assert_eq!(resp2["result"]["stopReason"], "end_turn");
    assert!(
        chunks2.iter().any(|c| c.contains("2:alpha;beta")),
        "expected turn 2 accumulated state in chunks: {chunks2:?}"
    );

    // 5. Enter waiting state, send session/cancel, verify cancelled stopReason.
    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 5, "method": "session/prompt",
            "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "slow"}]}
        }),
    );
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for `waiting` update");
        if line.contains("waiting") {
            break;
        }
    }
    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "method": "session/cancel",
            "params": {"sessionId": session_id}
        }),
    );
    let (_, cancel_resp) = recv_until_id(&rx, 5);
    assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");

    // 6. Drop stdin (EOF) and verify clean exit code 0.
    drop(stdin);
    let status = child.wait().expect("wait for acp subprocess");
    let _ = reader_thread.join();
    assert!(status.success(), "expected clean EOF exit, got {status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inspect_secret_availability_checks_env_file_and_keychain_honestly() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = make_cli_temp_dir("starness_cli_inspect_secrets");
    let mock_kc = dir.join("mock_keychain.json");
    let secret_file = dir.join("api.secret");
    let chart_path = dir.join("secrets_inspect.star");

    let env_name = format!("STARNESS_INSPECT_ENV_{}", std::process::id());
    let kc_name = format!("STARNESS_INSPECT_KC_{}", std::process::id());

    std::fs::write(
        &chart_path,
        format!(
            r#"
load("@starness/secrets", "SecretSource", "secret")
load("@starness/exec", "invoke_cmd")

S = state_space("run", "done")
chart = statechart(
    id = "inspect_secrets_demo",
    initial = S.run,
    states = {{
        S.run: state(
            invoke = invoke_cmd(
                cmd = ["echo", "ok"],
                env = {{
                    "ENV_TOK": secret({env_name:?}),
                    "FILE_TOK": secret({secret_file_path:?}, source = SecretSource.file),
                    "KC_TOK": secret({kc_name:?}, source = SecretSource.keychain),
                }},
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    }},
)
"#,
            secret_file_path = secret_file.to_string_lossy()
        ),
    )
    .expect("write secrets_inspect.star");

    let set_mock_secret = |machine: Option<&str>, name: &str, value: &str| {
        let mut cmd = Command::new(bin_path());
        cmd.args(["secrets", "set"]);
        if let Some(m) = machine {
            cmd.args(["--machine", m]);
        }
        cmd.arg(name)
            .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_kc)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut p = cmd.spawn().expect("spawn secrets set");
        writeln!(p.stdin.take().unwrap(), "{value}").unwrap();
        let out = p.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "secrets set failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // 1. All three missing -> human output reports MISSING for env, file, and keychain.
    let missing = Command::new(bin_path())
        .arg("inspect")
        .arg(&chart_path)
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_kc)
        .env_remove(&env_name)
        .output()
        .expect("inspect all missing");
    assert!(missing.status.success());
    let missing_out = String::from_utf8_lossy(&missing.stdout);
    let env_line = missing_out.lines().find(|l| l.contains(&env_name)).unwrap();
    let file_line = missing_out.lines().find(|l| l.contains("api.secret")).unwrap();
    let kc_line = missing_out.lines().find(|l| l.contains(&kc_name)).unwrap();
    assert!(env_line.contains("MISSING"), "env line: {env_line}");
    assert!(file_line.contains("MISSING"), "file line: {file_line}");
    assert!(kc_line.contains("MISSING"), "kc line: {kc_line}");

    // 2. Env unset + scoped keychain fallback, file present, keychain present -> all OK with honest source.
    set_mock_secret(Some("inspect_secrets_demo"), &env_name, "fallback_val");
    set_mock_secret(None, &kc_name, "kc_val");
    std::fs::write(&secret_file, "file_val\n").unwrap();

    let fallback = Command::new(bin_path())
        .arg("inspect")
        .arg(&chart_path)
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_kc)
        .env_remove(&env_name)
        .output()
        .expect("inspect keychain fallback + file + kc");
    assert!(fallback.status.success());
    let fallback_out = String::from_utf8_lossy(&fallback.stdout);
    let env_line2 = fallback_out.lines().find(|l| l.contains(&env_name)).unwrap();
    let file_line2 = fallback_out.lines().find(|l| l.contains("api.secret")).unwrap();
    let kc_line2 = fallback_out.lines().find(|l| l.contains(&kc_name)).unwrap();
    assert!(env_line2.contains("OK (keychain)"), "env fallback line: {env_line2}");
    assert!(file_line2.contains("OK (file)"), "file present line: {file_line2}");
    assert!(kc_line2.contains("OK (keychain)"), "kc present line: {kc_line2}");

    // 3. Env explicitly set -> reports `OK (env)`.
    let env_present = Command::new(bin_path())
        .arg("inspect")
        .arg(&chart_path)
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_kc)
        .env(&env_name, "direct_env_val")
        .output()
        .expect("inspect env present");
    assert!(env_present.status.success());
    let env_present_out = String::from_utf8_lossy(&env_present.stdout);
    let env_line3 = env_present_out.lines().find(|l| l.contains(&env_name)).unwrap();
    assert!(env_line3.contains("OK (env)"), "env direct line: {env_line3}");

    // 4. JSON mode reports all three static secret declarations cleanly (zero I/O).
    let json_out = Command::new(bin_path())
        .args(["inspect", "--json", "--no-diagram"])
        .arg(&chart_path)
        .env("STARNESS_KEYCHAIN_MOCK_FILE", &mock_kc)
        .output()
        .expect("inspect --json");
    assert!(json_out.status.success());
    let parsed: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&json_out.stdout)).expect("valid JSON");
    let secrets = parsed["secrets"].as_array().expect("secrets array");
    assert_eq!(secrets.len(), 3, "expected 3 secrets in JSON: {parsed}");
    let sources: Vec<&str> = secrets
        .iter()
        .filter_map(|s| s["source"].as_str())
        .collect();
    assert!(sources.contains(&"env"), "sources: {sources:?}");
    assert!(sources.contains(&"file"), "sources: {sources:?}");
    assert!(sources.contains(&"keychain"), "sources: {sources:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_rejects_secret_in_context_and_final_state_output() {
    let dir = make_cli_temp_dir("starness_cli_secret_positions");

    // 1. Disallowed `secret(...)` in static `context = ...` produces spanned diagnostic.
    let bad_ctx = dir.join("bad_ctx.star");
    std::fs::write(
        &bad_ctx,
        r#"
load("@starness/secrets", "secret")
S = state_space("idle")
chart = statechart(
    id = "bad_secret_ctx_cli",
    initial = S.idle,
    context = {"token": secret("API_KEY")},
    states = {
        S.idle: state(),
    },
)
"#,
    )
    .expect("write bad_ctx.star");
    let ctx_out = Command::new(bin_path())
        .arg("check")
        .arg(&bad_ctx)
        .output()
        .expect("starness check bad_ctx.star");
    assert!(
        !ctx_out.status.success(),
        "secret in context must fail `starness check`"
    );
    let ctx_stderr = String::from_utf8_lossy(&ctx_out.stderr);
    assert!(
        ctx_stderr.contains("context") && ctx_stderr.contains("secret"),
        "expected context secret diagnostic, got:\n{ctx_stderr}"
    );
    assert!(
        ctx_stderr.contains("bad_ctx.star"),
        "expected spanned file path in diagnostic, got:\n{ctx_stderr}"
    );

    // 2. Disallowed `secret(...)` in static `final_state(output = {...})`.
    let bad_out = dir.join("bad_final_output.star");
    std::fs::write(
        &bad_out,
        r#"
load("@starness/secrets", "secret")
S = state_space("go", "done")
chart = statechart(
    id = "bad_secret_output_cli",
    initial = S.go,
    states = {
        S.go: state(always = outcome(target = S.done)),
        S.done: final_state(output = {"leaked": secret("API_KEY")}),
    },
)
"#,
    )
    .expect("write bad_final_output.star");
    let final_out = Command::new(bin_path())
        .arg("check")
        .arg(&bad_out)
        .output()
        .expect("starness check bad_final_output.star");
    assert!(
        !final_out.status.success(),
        "secret in final_state output must fail `starness check`"
    );
    let final_stderr = String::from_utf8_lossy(&final_out.stderr);
    assert!(
        final_stderr.to_lowercase().contains("secret"),
        "expected secret rejection diagnostic for final_state output, got:\n{final_stderr}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_bridge_fails_closed_without_or_with_wrong_token_env() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    // 1. Missing STARNESS_MCP_BRIDGE_TOKEN must exit non-zero immediately.
    let missing = Command::new(bin_path())
        .args(["mcp-bridge", "--addr", "127.0.0.1:1"])
        .env_remove("STARNESS_MCP_BRIDGE_TOKEN")
        .output()
        .expect("run mcp-bridge without token");
    assert!(
        !missing.status.success(),
        "mcp-bridge must fail closed without STARNESS_MCP_BRIDGE_TOKEN"
    );
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("STARNESS_MCP_BRIDGE_TOKEN"),
        "expected missing env var message, got:\n{stderr}"
    );

    // 2. Wrong STARNESS_MCP_BRIDGE_TOKEN must be rejected by server handshake and return no tools.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bridge server");
    let addr = listener.local_addr().expect("local addr");
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept bridge");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read handshake");
        let handshake: serde_json::Value =
            serde_json::from_str(line.trim()).expect("parse handshake");
        assert_eq!(handshake["__starness_bridge_token__"], "bad-secret");
        // Reject by closing immediately without replying.
    });

    let mut child = Command::new(bin_path())
        .args(["mcp-bridge", "--addr", &addr.to_string()])
        .env("STARNESS_MCP_BRIDGE_TOKEN", "bad-secret")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp-bridge with wrong token");
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list"}}"#
        )
        .expect("write tools/list");
    }
    let output = child.wait_with_output().expect("wait mcp-bridge");
    server.join().expect("server thread");
    assert!(
        output.stdout.is_empty(),
        "expected no tool response on rejected handshake, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn clock_module_cli_check_test_run_inspect_diagram_and_invalid_tz() {
    let dir = std::env::temp_dir().join(format!(
        "starness_clock_cli_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let chart_path = dir.join("clock_wf.star");
    let test_path = dir.join("clock_wf_test.star");
    let bad_path = dir.join("clock_bad_tz.star");

    std::fs::write(
        &chart_path,
        r#"
load("@starness/clock", "invoke_clock", "clock_result")

Ctx = record(tz_in = field(str, "UTC"), epoch_ms = field(int, 0), rfc3339 = field(str, ""))
S = state_space("stamp", "done")
chart = statechart(
    id = "clock_cli_wf",
    initial = S.stamp,
    context = Ctx(),
    states = {
        S.stamp: state(
            invoke = invoke_clock(
                tz = lambda ctx: ctx.tz_in,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(
                        ctx,
                        epoch_ms = clock_result(ev).epoch_ms,
                        rfc3339 = clock_result(ev).rfc3339,
                    ),
                ),
            ),
        ),
        S.done: final_state(output = lambda ctx: {"epoch_ms": ctx.epoch_ms, "rfc3339": ctx.rfc3339}),
    },
)
"#,
    )
    .unwrap();

    std::fs::write(
        &test_path,
        r#"
load("@starness/test", "suite", "scenario", "assert_terminal")
load("clock_wf.star", "S", machine = "chart")

test_suite = suite(
    machine = machine,
    scenarios = [
        scenario(
            name = "reads_virtual_clock_without_mock",
            steps = [],
            expect = [assert_terminal(S.done)],
        ),
    ],
)
"#,
    )
    .unwrap();

    std::fs::write(
        &bad_path,
        r#"
load("@starness/clock", "invoke_clock")
S = state_space("stamp", "done")
chart = statechart(
    id = "bad_clock",
    initial = S.stamp,
    states = {
        S.stamp: state(invoke = invoke_clock(tz = "America/New_York", on_done = S.done)),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();

    let check_ok = Command::new(bin_path())
        .args(["check", chart_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(check_ok.status.success(), "{}", String::from_utf8_lossy(&check_ok.stderr));

    let check_bad = Command::new(bin_path())
        .args(["check", bad_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!check_bad.status.success(), "invalid static tz should fail check");
    let bad_stderr = String::from_utf8_lossy(&check_bad.stderr);
    assert!(bad_stderr.contains("unsupported timezone"), "stderr: {bad_stderr}");

    let test_out = Command::new(bin_path())
        .args(["test", test_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        test_out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );

    for extra in [&[][..], &["--async"][..]] {
        let mut cmd = Command::new(bin_path());
        cmd.arg("run").arg(&chart_path).args(extra).args(["--trace", "-"]);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let recs = parse_jsonl(&String::from_utf8_lossy(&out.stdout));
        let done = recs.iter().rfind(|r| r["kind"] == "transition").unwrap();
        assert_eq!(done["to"], serde_json::json!(["done"]));
        assert!(done["context"]["epoch_ms"].as_i64().unwrap() > 0);
        assert!(done["context"]["rfc3339"].as_str().unwrap().ends_with('Z'));
    }

    let inspect_out = Command::new(bin_path())
        .args(["inspect", chart_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(inspect_out.status.success(), "{}", String::from_utf8_lossy(&inspect_out.stderr));

    let diag_out = Command::new(bin_path())
        .args(["diagram", chart_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(diag_out.status.success(), "{}", String::from_utf8_lossy(&diag_out.stderr));
    assert!(String::from_utf8_lossy(&diag_out.stdout).contains("stateDiagram-v2"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_json_contract_for_valid_invalid_and_ui_errors() {
    use starness_runtime::{CheckSuiteReport, HEADLESS_SCHEMA_VERSION};

    // 1. Valid chart
    let ok_out = Command::new(bin_path())
        .args(["check", "--json"])
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .output()
        .expect("run starness check --json on valid fixture");
    assert!(ok_out.status.success(), "stderr: {}", String::from_utf8_lossy(&ok_out.stderr));
    let ok_report: CheckSuiteReport = serde_json::from_slice(&ok_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout: {e}\n{}", String::from_utf8_lossy(&ok_out.stdout)));
    assert_eq!(ok_report.schema_version, HEADLESS_SCHEMA_VERSION);
    assert!(ok_report.ok);
    assert_eq!(ok_report.files.len(), 1);
    assert!(ok_report.files[0].ok);
    assert_eq!(ok_report.files[0].kind, "statechart");
    assert_eq!(ok_report.files[0].machine_id.as_deref(), Some("order_workflow"));
    assert!(ok_report.files[0].diagnostics.is_empty());

    // 2. Invalid IR chart
    let dir = std::env::temp_dir().join(format!("starness_check_json_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bad_path = dir.join("bad_target.star");
    std::fs::write(
        &bad_path,
        r#"
S = state_space("idle", "missing")
chart = statechart(
    id = "bad_json_ir",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.missing)]),
    },
)
"#,
    )
    .unwrap();
    let bad_out = Command::new(bin_path())
        .args(["check", "--json"])
        .arg(&bad_path)
        .output()
        .expect("run starness check --json on broken fixture");
    assert!(!bad_out.status.success(), "invalid file must exit non-zero");
    let bad_report: CheckSuiteReport = serde_json::from_slice(&bad_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout on error: {e}\n{}", String::from_utf8_lossy(&bad_out.stdout)));
    assert_eq!(bad_report.schema_version, HEADLESS_SCHEMA_VERSION);
    assert!(!bad_report.ok);
    assert_eq!(bad_report.files.len(), 1);
    assert!(!bad_report.files[0].ok);
    assert!(!bad_report.files[0].diagnostics.is_empty());
    let d = &bad_report.files[0].diagnostics[0];
    assert_eq!(d.severity, "error");
    assert_eq!(d.code.as_deref(), Some("unknown-target"));
    assert!(d.line.is_some());
    assert!(d.column.is_some());

    // 3. Invalid --ui view-sheet error included in diagnostics
    let bad_ui = dir.join("bad.ui.json");
    std::fs::write(
        &bad_ui,
        r#"{
  "version": "1",
  "machine": "order_workflow",
  "views": {
    "nonexistent_state": {
      "root": "r",
      "elements": {
        "r": { "type": "Text", "props": { "text": "oops" } }
      }
    }
  }
}"#,
    )
    .unwrap();
    let ui_out = Command::new(bin_path())
        .args(["check", "--json", "--ui"])
        .arg(&bad_ui)
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .output()
        .expect("run starness check --json --ui");
    assert!(!ui_out.status.success(), "invalid ui sheet must exit non-zero");
    let ui_report: CheckSuiteReport = serde_json::from_slice(&ui_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout on ui error: {e}\n{}", String::from_utf8_lossy(&ui_out.stdout)));
    assert!(!ui_report.ok);
    assert!(
        ui_report.files[0]
            .diagnostics
            .iter()
            .any(|diag| diag.severity == "error" && diag.message.contains("nonexistent_state")),
        "expected ui error diagnostic, got: {:?}",
        ui_report.files[0].diagnostics
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_json_contract_passing_and_failing_suites() {
    let dir = std::env::temp_dir().join(format!("starness_test_json_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let pass_path = dir.join("pass_test.star");
    std::fs::write(
        &pass_path,
        r#"
load("@starness/test", "assert_state", "scenario", "send_event", "suite")
S = state_space("idle", "done")
chart = statechart(
    id = "t_pass",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(),
    },
)
tests = suite(
    machine = chart,
    scenarios = [scenario("goes_done", steps = [send_event("GO"), assert_state(S.done)])],
)
"#,
    )
    .unwrap();

    let ok_out = Command::new(bin_path())
        .args(["test", "--json"])
        .arg(&pass_path)
        .output()
        .expect("run starness test --json pass");
    assert!(ok_out.status.success(), "stderr: {}", String::from_utf8_lossy(&ok_out.stderr));
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout: {e}\n{}", String::from_utf8_lossy(&ok_out.stdout)));
    assert_eq!(ok_json["passed"], 1);
    assert_eq!(ok_json["failed"], 0);

    let fail_path = dir.join("fail_test.star");
    std::fs::write(
        &fail_path,
        r#"
load("@starness/test", "assert_state", "scenario", "suite")
S = state_space("idle", "done")
chart = statechart(
    id = "t_fail",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(),
    },
)
tests = suite(
    machine = chart,
    scenarios = [scenario("expects_wrong", steps = [assert_state(S.done)])],
)
"#,
    )
    .unwrap();
    let fail_out = Command::new(bin_path())
        .args(["test", "--json"])
        .arg(&fail_path)
        .output()
        .expect("run starness test --json fail");
    assert!(!fail_out.status.success(), "failing suite must exit non-zero");
    let fail_json: serde_json::Value = serde_json::from_slice(&fail_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout: {e}\n{}", String::from_utf8_lossy(&fail_out.stdout)));
    assert_eq!(fail_json["passed"], 0);
    assert_eq!(fail_json["failed"], 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_contract_sync_async_and_error_paths() {
    use starness_runtime::{HEADLESS_SCHEMA_VERSION, RunResult};

    // Sync run
    let sync_out = Command::new(bin_path())
        .args(["run", "--json"])
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .args(["--event", r#"{"type":"APPROVED","amount":250}"#])
        .args(["--event", "CHARGE_OK"])
        .output()
        .expect("run starness run --json sync");
    assert!(sync_out.status.success(), "stderr: {}", String::from_utf8_lossy(&sync_out.stderr));
    let sync_res: RunResult = serde_json::from_slice(&sync_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout: {e}\n{}", String::from_utf8_lossy(&sync_out.stdout)));
    assert_eq!(sync_res.schema_version, HEADLESS_SCHEMA_VERSION);
    assert!(sync_res.ok);
    assert_eq!(sync_res.machine_id, "order_workflow");
    assert_eq!(sync_res.status, "done");
    assert!(sync_res.done);
    assert!(!sync_res.final_states.is_empty());
    assert!(sync_res.transitions >= 2);
    assert!(sync_res.error.is_none());

    // Async run
    let async_out = Command::new(bin_path())
        .args(["run", "--json", "--async"])
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .args(["--event", r#"{"type":"APPROVED","amount":250}"#])
        .args(["--event", "CHARGE_OK"])
        .output()
        .expect("run starness run --json --async");
    assert!(async_out.status.success(), "stderr: {}", String::from_utf8_lossy(&async_out.stderr));
    let async_res: RunResult = serde_json::from_slice(&async_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout: {e}\n{}", String::from_utf8_lossy(&async_out.stdout)));
    assert_eq!(async_res.schema_version, HEADLESS_SCHEMA_VERSION);
    assert!(async_res.ok);
    assert_eq!(async_res.machine_id, "order_workflow");
    assert_eq!(async_res.status, "done");
    assert!(async_res.done);
    assert!(async_res.transitions >= 2);

    // Pre-execution error path emits pure RunResult JSON with ok=false and non-zero exit
    let err_out = Command::new(bin_path())
        .args(["run", "--json"])
        .arg(workspace_file("tests/fixtures/order_workflow.star"))
        .args(["--context", "not-json"])
        .output()
        .expect("run starness run --json bad context");
    assert!(!err_out.status.success(), "bad context must exit non-zero");
    let err_res: RunResult = serde_json::from_slice(&err_out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout on error: {e}\n{}", String::from_utf8_lossy(&err_out.stdout)));
    assert_eq!(err_res.schema_version, HEADLESS_SCHEMA_VERSION);
    assert!(!err_res.ok);
    assert_eq!(err_res.status, "error");
    assert!(err_res.error.is_some());
}

#[test]
fn eval_json_contract_emits_versioned_multi_trial_report() {
    use starness_runtime::{EvalSuiteReport, HEADLESS_SCHEMA_VERSION};

    let dir = std::env::temp_dir().join(format!("starness_eval_json_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out_dir = dir.join("artifacts");
    std::fs::create_dir_all(&dir).unwrap();

    let eval_path = dir.join("offline_eval.star");
    std::fs::write(
        &eval_path,
        r#"
load("@starness/eval", "eval_case", "eval_suite", "grade_final_state", "send_event")

S = state_space("waiting", "done")
chart = statechart(
    id = "offline_eval_cli",
    initial = S.waiting,
    states = {
        S.waiting: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(output = {"ok": True}),
    },
)

evals = eval_suite(
    name = "offline_cli_suite",
    machine = chart,
    trials = 2,
    concurrency = 2,
    dataset = [
        eval_case(name = "c1", events = [send_event("GO")], expected = {"state": "done"}),
    ],
    graders = [grade_final_state()],
)
"#,
    )
    .unwrap();

    let out = Command::new(bin_path())
        .args(["eval", "--json", "--out"])
        .arg(&out_dir)
        .arg(&eval_path)
        .output()
        .expect("run starness eval --json");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let payload: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON stdout: {e}\n{}", String::from_utf8_lossy(&out.stdout)));
    assert_eq!(payload["schema_version"], HEADLESS_SCHEMA_VERSION);
    let suite_report: EvalSuiteReport = serde_json::from_value(payload["suites"][0]["report"].clone())
        .expect("nested report must deserialize as EvalSuiteReport");
    assert_eq!(suite_report.schema_version, HEADLESS_SCHEMA_VERSION);
    assert_eq!(suite_report.trials.len(), 2);
    for attempt in [1u32, 2u32] {
        let trial = suite_report
            .trials
            .iter()
            .find(|t| t.attempt == attempt)
            .expect("attempt present");
        assert_eq!(trial.final_states, vec!["done"]);
        assert!(trial.tool_errors.is_empty());
        let atif_path = trial.atif_path.as_deref().expect("atif_path populated");
        assert!(atif_path.contains(&format!("attempt_{attempt}/agent/trajectory.json")));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_json_error_contracts_and_flag_conflicts_exit_nonzero_with_real_errors() {
    use starness_runtime::{HEADLESS_SCHEMA_VERSION, RunResult};

    let wf = workspace_file("tests/fixtures/order_workflow.star");

    // --trace - conflict
    let trace_out = Command::new(bin_path())
        .args(["run", "--json", "--trace", "-"])
        .arg(&wf)
        .output()
        .expect("run --json --trace -");
    assert!(!trace_out.status.success());
    let trace_res: RunResult = serde_json::from_slice(&trace_out.stdout).expect("pure JSON stdout");
    assert_eq!(trace_res.schema_version, HEADLESS_SCHEMA_VERSION);
    assert!(!trace_res.ok);
    assert!(trace_res.error.as_deref().is_some_and(|e| e.contains("--trace -")));

    // --interactive conflict
    let int_out = Command::new(bin_path())
        .args(["run", "--json", "--interactive"])
        .arg(&wf)
        .output()
        .expect("run --json --interactive");
    assert!(!int_out.status.success());
    let int_res: RunResult = serde_json::from_slice(&int_out.stdout).expect("pure JSON stdout");
    assert!(!int_res.ok);
    assert!(int_res.error.as_deref().is_some_and(|e| e.contains("--interactive")));

    // Invalid --event surfaces real parse error, never generic "run failed"
    let ev_out = Command::new(bin_path())
        .args(["run", "--json", "--event", "{bad json"])
        .arg(&wf)
        .output()
        .expect("run --json bad event");
    assert!(!ev_out.status.success());
    let ev_res: RunResult = serde_json::from_slice(&ev_out.stdout).expect("pure JSON stdout");
    assert!(!ev_res.ok);
    let err_msg = ev_res.error.unwrap_or_default();
    assert_ne!(err_msg, "run failed");
    assert!(err_msg.contains("parsing event"), "got: {err_msg}");

    // Runtime final output failure surfaces ok=false, exit 1, and actual error
    let dir = std::env::temp_dir().join(format!("starness_run_err_json_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bad_wf = dir.join("boom.star");
    std::fs::write(
        &bad_wf,
        r#"
S = state_space("idle", "done")
def boom(ctx):
    fail("cli final output boom")
chart = statechart(
    id = "cli_boom",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(output = boom),
    },
)
"#,
    )
    .unwrap();
    for extra in [&[][..], &["--async"][..]] {
        let mut cmd = Command::new(bin_path());
        cmd.args(["run", "--json"]).args(extra).arg(&bad_wf).args(["--event", "GO"]);
        let out = cmd.output().expect("run boom.star");
        assert!(!out.status.success(), "must exit non-zero for {extra:?}");
        let res: RunResult = serde_json::from_slice(&out.stdout).expect("pure JSON stdout");
        assert!(!res.ok);
        assert_eq!(res.status, "error");
        assert!(
            res.error.as_deref().is_some_and(|e| e.contains("cli final output boom")),
            "unexpected error for {extra:?}: {:?}",
            res.error
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_test_and_eval_json_handle_spaces_models_ui_and_early_errors() {
    use starness_runtime::{CheckSuiteReport, HEADLESS_SCHEMA_VERSION};

    let base = std::env::temp_dir().join(format!("starness_cli_json_edges_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let spaced = base.join("my workflows");
    std::fs::create_dir_all(&spaced).unwrap();

    // 1. check --json: file in directory with spaces + model-error + model-warning + unmatched UI
    let bad_model = spaced.join("bad model.star");
    std::fs::write(
        &bad_model,
        r#"
load("@starness/llm", "invoke_llm")
S = state_space("ask", "done")
chart = statechart(
    id = "cli_bad_model",
    initial = S.ask,
    states = {
        S.ask: state(invoke = invoke_llm(model = "typesafe/jev-1.14", prompt = "hi", on_done = S.done)),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();
    let warn_model = spaced.join("warn model.star");
    std::fs::write(
        &warn_model,
        r#"
load("@starness/llm", "invoke_llm")
S = state_space("ask", "done")
chart = statechart(
    id = "cli_warn_model",
    initial = S.ask,
    states = {
        S.ask: state(invoke = invoke_llm(model = "local-custom-abc", prompt = "hi", on_done = S.done)),
        S.done: final_state(),
    },
)
"#,
    )
    .unwrap();
    let unmatched_ui = spaced.join("ghost.ui.json");
    std::fs::write(
        &unmatched_ui,
        r#"{"version":"1","machine":"does_not_exist","views":{}}"#,
    )
    .unwrap();

    let mixed_out = Command::new(bin_path())
        .args(["check", "--json", "--ui"])
        .arg(&unmatched_ui)
        .arg(&bad_model)
        .arg(&warn_model)
        .output()
        .expect("check --json mixed");
    assert!(!mixed_out.status.success());
    let report: CheckSuiteReport = serde_json::from_slice(&mixed_out.stdout).expect("pure JSON");
    assert_eq!(report.schema_version, HEADLESS_SCHEMA_VERSION);
    assert!(!report.ok);
    assert_eq!(report.files.len(), 3);
    assert!(report.files[0].diagnostics.iter().any(|d| d.code.as_deref() == Some("model-error")));
    assert!(report.files[1].ok);
    assert!(report.files[1].diagnostics.iter().any(|d| d.code.as_deref() == Some("model-warning")));
    assert!(report.files[2].diagnostics.iter().any(|d| d.code.as_deref() == Some("unmatched-ui-sheet")));

    // Missing UI file -> ui-load-error
    let missing_ui_out = Command::new(bin_path())
        .args(["check", "--json", "--ui"])
        .arg(base.join("nope.ui.json"))
        .arg(&warn_model)
        .output()
        .expect("check --json missing ui");
    assert!(!missing_ui_out.status.success());
    let ui_report: CheckSuiteReport = serde_json::from_slice(&missing_ui_out.stdout).expect("pure JSON");
    assert!(!ui_report.ok);
    assert!(ui_report.files[0].diagnostics.iter().any(|d| d.code.as_deref() == Some("ui-load-error")));

    // 2. eval --json early error + partial suite compile failure
    let eval_missing = Command::new(bin_path())
        .args(["eval", "--json"])
        .arg(base.join("missing_eval.star"))
        .output()
        .expect("eval --json missing");
    assert!(!eval_missing.status.success());
    let ev_err: serde_json::Value = serde_json::from_slice(&eval_missing.stdout).expect("pure JSON");
    assert_eq!(ev_err["schema_version"], HEADLESS_SCHEMA_VERSION);
    assert_eq!(ev_err["ok"], false);
    assert!(ev_err["error"].as_str().is_some_and(|s| s.contains("does not exist")));

    let broken_eval = spaced.join("broken_eval.star");
    std::fs::write(&broken_eval, "def oops(\n").unwrap();
    let ok_eval = spaced.join("ok_eval.star");
    std::fs::write(
        &ok_eval,
        r#"
load("@starness/eval", "eval_case", "eval_suite", "grade_final_state", "send_event")
S = state_space("a", "b")
chart = statechart(id = "ok_eval_m", initial = S.a, states = { S.a: state(on = [transition(event = "GO", target = S.b)]), S.b: final_state() })
suite = eval_suite(name = "ok_s", machine = chart, trials = 1, dataset = [eval_case(name = "c", events = [send_event("GO")], expected = {"state": "b"})], graders = [grade_final_state()])
"#,
    )
    .unwrap();
    let partial_eval_out = Command::new(bin_path())
        .args(["eval", "--json"])
        .arg(&broken_eval)
        .arg(&ok_eval)
        .output()
        .expect("eval --json partial failure");
    assert!(!partial_eval_out.status.success());
    let partial_eval: serde_json::Value =
        serde_json::from_slice(&partial_eval_out.stdout).expect("pure JSON");
    assert_eq!(partial_eval["schema_version"], HEADLESS_SCHEMA_VERSION);
    assert_eq!(partial_eval["ok"], false);
    assert_eq!(partial_eval["suites"].as_array().unwrap().len(), 2);
    assert_eq!(partial_eval["suites"][0]["ok"], false);
    assert!(!partial_eval["suites"][0]["diagnostics"].as_array().unwrap().is_empty());
    assert_eq!(partial_eval["suites"][1]["ok"], true);

    // 3. test --json early error
    let test_empty = Command::new(bin_path())
        .args(["test", "--json"])
        .arg(&base)
        .output()
        .expect("test --json no tests");
    assert!(!test_empty.status.success());
    let t_err: serde_json::Value = serde_json::from_slice(&test_empty.stdout).expect("pure JSON");
    assert_eq!(t_err["ok"], false);
    assert!(t_err["error"].as_str().is_some_and(|s| s.contains("*_test.star")));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn serve_refuses_unauthenticated_non_loopback_bind_and_honors_env_token() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::process::Stdio;

    let chart_path = workspace_file("examples/01_chat_harness.star");

    // 1. Real binary refuses non-loopback bind without STARNESS_SERVE_TOKEN / --auth-token.
    let failed = Command::new(bin_path())
        .arg("serve")
        .arg(&chart_path)
        .arg("--bind")
        .arg("0.0.0.0:0")
        .env_remove("STARNESS_SERVE_TOKEN")
        .output()
        .expect("run starness serve 0.0.0.0:0");
    assert!(
        !failed.status.success(),
        "expected non-zero exit for unauthenticated non-loopback bind"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("STARNESS_SERVE_TOKEN"),
        "expected clear error mentioning STARNESS_SERVE_TOKEN: {stderr}"
    );

    // 2. Real binary with STARNESS_SERVE_TOKEN rejects unauthenticated (401) and accepts Bearer token.
    let mut child = Command::new(bin_path())
        .arg("serve")
        .arg(&chart_path)
        .arg("--bind")
        .arg("127.0.0.1:0")
        .env("STARNESS_SERVE_TOKEN", "cli-e2e-secret")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn authenticated starness serve");

    let mut stdout_reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    stdout_reader.read_line(&mut line).expect("read bind line");
    let addr = line
        .split("http://")
        .nth(1)
        .expect("http:// URL in stdout")
        .trim()
        .to_owned();

    let send_raw = |req: &str| -> (u16, String) {
        let mut stream = TcpStream::connect(&addr).expect("connect serve");
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let code = resp
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, resp)
    };

    let (h_code, _) = send_raw(&format!(
        "GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    ));
    assert_eq!(h_code, 200, "/health must remain public");

    let (unauth_code, unauth_resp) = send_raw(&format!(
        "GET /machines HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    ));
    assert_eq!(unauth_code, 401, "expected 401 without token: {unauth_resp}");
    assert!(
        unauth_resp.to_ascii_lowercase().contains("www-authenticate: bearer"),
        "expected WWW-Authenticate header: {unauth_resp}"
    );

    let (auth_code, auth_resp) = send_raw(&format!(
        "GET /machines HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer cli-e2e-secret\r\nConnection: close\r\n\r\n"
    ));
    assert_eq!(auth_code, 200, "expected 200 with valid Bearer token: {auth_resp}");

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn statechart_native_cli_diagram_inspect_run_validation_and_markdown_contracts() {
    let dir = std::env::temp_dir().join(format!(
        "starness_native_cli_e2e_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let star_file = dir.join("approval.star");
    std::fs::write(
        &star_file,
        r#"
Input = record(
    topic = field(str),
)
Ctx = record(
    topic = field(str, ""),
    note = field(str, ""),
)
ApprovePayload = record(
    note = field(str),
)
S = state_space("reviewing", "approved", "failed")

chart = statechart(
    id = "approval_e2e",
    description = "Typed approval flow",
    initial = S.reviewing,
    input = Input,
    context = lambda inp: Ctx(topic = inp.topic),
    events = {
        "APPROVE": ApprovePayload,
        "FAIL": None,
    },
    states = {
        S.reviewing: state(
            description = "Waiting for reviewer decision",
            on = [
                transition(
                    event = "APPROVE",
                    target = S.approved,
                    assign = lambda ctx, ev: ctx.set(note = ev.note),
                ),
                transition(event = "FAIL", target = S.failed),
            ],
        ),
        S.approved: final_state(),
        S.failed: final_state(),
    },
)
"#,
    )
    .unwrap();

    // 1. `starness diagram --format json` outputs the SimplifiedGraph JSON IR.
    let diag = Command::new(bin_path())
        .args(["diagram", star_file.to_str().unwrap(), "--format", "json"])
        .output()
        .unwrap();
    assert!(diag.status.success(), "stderr: {}", String::from_utf8_lossy(&diag.stderr));
    let diag_json: serde_json::Value = serde_json::from_slice(&diag.stdout).unwrap();
    let diag_nodes = diag_json["nodes"].as_array().unwrap();
    assert!(diag_nodes.iter().any(|n| n["id"] == "reviewing"), "diag:\n{diag_json}");
    assert!(diag_nodes.iter().any(|n| n["id"] == "approved"), "diag:\n{diag_json}");

    // 2. `starness inspect --json` includes input_schema, accepted_events, simplified_graph.
    let insp_json = Command::new(bin_path())
        .args(["inspect", star_file.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(insp_json.status.success());
    let insp: serde_json::Value = serde_json::from_slice(&insp_json.stdout).unwrap();
    assert_eq!(insp["description"], "Typed approval flow");
    assert!(insp["input_schema"]["properties"]["topic"].is_object());
    assert!(insp["simplified_graph"]["nodes"].is_array());
    assert!(
        insp["accepted_events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "APPROVE" && e["payload_schema"].is_object())
    );

    // 3. `starness inspect --format markdown` produces agent handoff markdown.
    let insp_md = Command::new(bin_path())
        .args(["inspect", star_file.to_str().unwrap(), "--format", "markdown"])
        .output()
        .unwrap();
    assert!(insp_md.status.success());
    let md_str = String::from_utf8_lossy(&insp_md.stdout);
    assert!(md_str.contains("# Starness Workflow: `approval_e2e`"));
    assert!(md_str.contains("## Launch Input Schema"));

    // 4. `starness run --input` parked in `reviewing` returns accepted_events + active_state_descriptions.
    let wait_out = Command::new(bin_path())
        .args([
            "run",
            star_file.to_str().unwrap(),
            "--input",
            r#"{"topic":"v0.5"}"#,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(wait_out.status.success(), "stderr: {}", String::from_utf8_lossy(&wait_out.stderr));
    let wait_json: serde_json::Value = serde_json::from_slice(&wait_out.stdout).unwrap();
    assert_eq!(wait_json["ok"], true);
    assert_eq!(wait_json["error_terminal"], false);
    assert_eq!(wait_json["active_state_descriptions"]["reviewing"], "Waiting for reviewer decision");
    assert_eq!(wait_json["accepted_events"][0]["name"], "APPROVE");
    assert!(!wait_json["next_commands"].as_array().unwrap().is_empty());

    // 5. Invalid typed event payload fails locally with `ok: false` JSON and non-zero exit.
    let bad_ev = Command::new(bin_path())
        .args([
            "run",
            star_file.to_str().unwrap(),
            "--input",
            r#"{"topic":"v0.5"}"#,
            "-e",
            "APPROVE",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_ev.status.success());
    let bad_json: serde_json::Value = serde_json::from_slice(&bad_ev.stdout).unwrap();
    assert_eq!(bad_json["ok"], false);
    assert!(
        bad_json["error"]
            .as_str()
            .unwrap_or("")
            .contains("missing required field(s): note"),
        "bad_json: {bad_json}"
    );

    // 6. Clean transition to error-named final state `failed` sets `error_terminal: true`, `ok: true`, exit 0.
    let err_term = Command::new(bin_path())
        .args([
            "run",
            star_file.to_str().unwrap(),
            "--input",
            r#"{"topic":"v0.5"}"#,
            "-e",
            "FAIL",
            "--json",
            "--stream",
        ])
        .output()
        .unwrap();
    assert!(err_term.status.success(), "stderr: {}", String::from_utf8_lossy(&err_term.stderr));
    let lines: Vec<&str> = std::str::from_utf8(&err_term.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    assert!(lines.len() >= 2, "expected NDJSON milestones + final result: {lines:?}");
    let final_res: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(final_res["ok"], true);
    assert_eq!(final_res["done"], true);
    assert_eq!(final_res["error_terminal"], true);

    // 7. `--format markdown` emits agent-readable Markdown handoff.
    let run_md = Command::new(bin_path())
        .args([
            "run",
            star_file.to_str().unwrap(),
            "--input",
            r#"{"topic":"v0.5"}"#,
            "--format",
            "markdown",
        ])
        .output()
        .unwrap();
    assert!(run_md.status.success());
    let run_md_str = String::from_utf8_lossy(&run_md.stdout);
    assert!(run_md_str.contains("# Starness Run: `approval_e2e`"));
    assert!(run_md_str.contains("## Accepted Events"));

    let _ = std::fs::remove_dir_all(&dir);
}
