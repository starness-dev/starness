//! Ephemeral turn-scoped MCP server (`artifact_tool` + `read_tool`) and `stdio` bridge.
//!
//! When an `invoke_agent(...)` state declares `tools = [...]`, the runtime spins up an isolated,
//! turn-scoped local listener backed by the compiled Starlark `CompiledAgentTool` definitions and
//! the machine's state-entry context snapshot. Subprocess agents connect via a lightweight `stdio`
//! MCP bridge (`starness mcp-bridge --addr ...` with `STARNESS_MCP_BRIDGE_TOKEN` in env, and a
//! stdlib Python fallback when `starness-runtime` is embedded outside `starness-cli`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};
use starness_starlark::{
    ArtifactMode, CompiledAgentTool, instantiate_record_with_registry,
};
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::values::OwnedFrozenValue;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::exec_ctx::{ExecCtx, ToolRuntimeScope};
use crate::trace::ProgressKind;

static BRIDGE_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

pub const MCP_BRIDGE_TOKEN_ENV: &str = "STARNESS_MCP_BRIDGE_TOKEN";
const HANDSHAKE_TOKEN_KEY: &str = "__starness_bridge_token__";
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Minimal stdlib-only Python TCP <-> stdio line relay used only when `starness-runtime` is
/// embedded in a host binary (such as `cargo test -p starness-runtime`) where the `starness`
/// CLI executable is not available on disk.
const PYTHON_STDIO_RELAY: &str = r#"
import json, os, socket, sys, threading
addr = sys.argv[1]
token = os.environ["STARNESS_MCP_BRIDGE_TOKEN"]
host, port = addr.rsplit(":", 1)
sock = socket.create_connection((host, int(port)))
sock.sendall((json.dumps({"__starness_bridge_token__": token}) + "\n").encode("utf-8"))
def pump_out():
    f = sock.makefile("rb")
    for line in f:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
t = threading.Thread(target=pump_out, daemon=True)
t.start()
for line in sys.stdin.buffer:
    sock.sendall(line)
try:
    sock.shutdown(socket.SHUT_WR)
except OSError:
    pass
t.join(timeout=2.0)
"#;

/// Command + arguments + environment for launching a `stdio` MCP bridge pointing at a [`TurnMcpServer`].
#[derive(Debug, Clone)]
pub struct BridgeLaunchSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl BridgeLaunchSpec {
    /// Formats an ACP v1 `session/new` `mcpServers` entry (`McpServerStdio`).
    pub fn to_acp_mcp_server(&self) -> Value {
        let env_entries: Vec<Value> = self
            .env
            .iter()
            .map(|(k, v)| json!({ "name": k, "value": v }))
            .collect();
        json!({
            "name": "starness",
            "command": self.command,
            "args": self.args,
            "env": env_entries,
        })
    }

    /// Formats a Claude CLI `--mcp-config` inline JSON string referencing env vars by placeholder
    /// so secret tokens stay out of process `argv` (callers must also pass `self.env` to the child).
    pub fn to_claude_mcp_config_json(&self) -> String {
        let env_refs: BTreeMap<&str, String> = self
            .env
            .keys()
            .map(|k| (k.as_str(), format!("${{{k}}}")))
            .collect();
        json!({
            "mcpServers": {
                "starness": {
                    "type": "stdio",
                    "command": self.command,
                    "args": self.args,
                    "env": env_refs,
                }
            }
        })
        .to_string()
    }

    /// Formats Codex CLI `-c mcp_servers.starness...` override flags, forwarding env vars by name
    /// so secret tokens stay out of process `argv` (callers must also pass `self.env` to the child).
    pub fn to_codex_cli_args(&self) -> Vec<String> {
        let cmd_lit = serde_json::to_string(&self.command).unwrap_or_default();
        let args_lit = serde_json::to_string(&self.args).unwrap_or_else(|_| "[]".to_owned());
        let env_keys: Vec<&str> = self.env.keys().map(String::as_str).collect();
        let env_vars_lit = serde_json::to_string(&env_keys).unwrap_or_else(|_| "[]".to_owned());
        vec![
            "-c".to_owned(),
            format!("mcp_servers.starness.command={cmd_lit}"),
            "-c".to_owned(),
            format!("mcp_servers.starness.args={args_lit}"),
            "-c".to_owned(),
            format!("mcp_servers.starness.env_vars={env_vars_lit}"),
        ]
    }
}

struct TurnState {
    artifacts: Map<String, Value>,
    submitted: HashSet<String>,
}

struct ServerContext {
    ordered_tools: Vec<CompiledAgentTool>,
    tools_by_name: HashMap<String, CompiledAgentTool>,
    runtime_scope: ToolRuntimeScope,
    exec: ExecCtx,
    token: String,
    state: Mutex<TurnState>,
}

/// Active turn-scoped MCP server bound on `127.0.0.1:<ephemeral_port>`.
pub struct TurnMcpServer {
    launch_spec: BridgeLaunchSpec,
    ctx: Arc<ServerContext>,
    accept_handle: JoinHandle<()>,
}

impl Drop for TurnMcpServer {
    fn drop(&mut self) {
        self.accept_handle.abort();
    }
}

impl TurnMcpServer {
    /// Starts an ephemeral turn MCP server if `input` declares non-empty `tools`.
    pub async fn start_if_configured(exec: &ExecCtx, input: &Value) -> anyhow::Result<Option<Self>> {
        let Some(tool_refs) = input.get("tools").and_then(Value::as_array) else {
            return Ok(None);
        };
        if tool_refs.is_empty() {
            return Ok(None);
        }

        let runtime_scope = exec.tool_runtime().cloned().ok_or_else(|| {
            anyhow::anyhow!(
                "`invoke_agent` declared MCP `tools`, but no compiled Starlark tool scope is active"
            )
        })?;

        let mut ordered_tools = Vec::with_capacity(tool_refs.len());
        let mut tools_by_name = HashMap::with_capacity(tool_refs.len());
        let mut initial_artifacts = Map::new();

        for item in tool_refs {
            let tool_idx = item
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "invalid tool entry in `invoke_agent`: expected tool id, got {item}"
                    )
                })?;
            let compiled = runtime_scope
                .tools
                .get(tool_idx)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing compiled MCP tool id `{tool_idx}`"))?;
            let tool_name = compiled.name().to_owned();
            if tools_by_name.contains_key(&tool_name) {
                bail!("duplicate MCP tool name `{tool_name}` in `invoke_agent`");
            }
            if let CompiledAgentTool::Artifact {
                mode: ArtifactMode::Append,
                ..
            } = &compiled
            {
                initial_artifacts.insert(tool_name.clone(), Value::Array(Vec::new()));
            }
            tools_by_name.insert(tool_name, compiled.clone());
            ordered_tools.push(compiled);
        }

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("failed to bind ephemeral localhost listener for turn MCP server")?;
        let local_addr = listener
            .local_addr()
            .context("failed to query local MCP listener address")?;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = BRIDGE_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
        let token = format!("sc-{}-{nanos:x}-{seq}", std::process::id());

        let launch_spec = resolve_bridge_launch_spec(&local_addr.to_string(), &token);

        let server_ctx = Arc::new(ServerContext {
            ordered_tools,
            tools_by_name,
            runtime_scope,
            exec: exec.clone(),
            token,
            state: Mutex::new(TurnState {
                artifacts: initial_artifacts,
                submitted: HashSet::new(),
            }),
        });

        let accept_ctx = Arc::clone(&server_ctx);
        let accept_handle = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let conn_ctx = Arc::clone(&accept_ctx);
                tokio::spawn(async move {
                    let _ = handle_bridge_connection(stream, conn_ctx).await;
                });
            }
        });

        Ok(Some(Self {
            launch_spec,
            ctx: server_ctx,
            accept_handle,
        }))
    }

    pub fn launch_spec(&self) -> &BridgeLaunchSpec {
        &self.launch_spec
    }

    /// Returns formatted names (`\`submit_plan\``) of `required = True` artifact tools not yet submitted.
    pub fn missing_required_tools(&self) -> Vec<String> {
        let guard = self
            .ctx
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut missing = Vec::new();
        for tool in &self.ctx.ordered_tools {
            if let CompiledAgentTool::Artifact {
                name,
                required: true,
                ..
            } = tool
                && !guard.submitted.contains(name)
            {
                missing.push(format!("`{name}`"));
            }
        }
        missing
    }

    /// For CLIs that return schema-constrained JSON instead of calling MCP tools (`agy -p --json-schema`):
    /// returns the single artifact tool's `(name, input_schema)`, rejecting turns that declare read tools
    /// or more than one artifact tool.
    pub fn structured_output_tool(&self) -> anyhow::Result<(String, Value)> {
        match self.ctx.ordered_tools.as_slice() {
            [tool @ CompiledAgentTool::Artifact { name, .. }] => {
                Ok((name.clone(), tool.input_schema().clone()))
            }
            _ => bail!(
                "structured-output agents support exactly one `artifact_tool(...)` and no `read_tool(...)`s"
            ),
        }
    }

    /// Validates and records `args` exactly as if the agent had called artifact tool `name` over MCP.
    pub fn submit_artifact(&self, name: &str, args: &Value) -> anyhow::Result<()> {
        let result = execute_mcp_tool_call(name, args, &self.ctx);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let msg = result["content"][0]["text"].as_str().unwrap_or("artifact rejected");
            bail!("{msg}");
        }
        Ok(())
    }

    /// Shuts down the listener, verifies all `required = True` artifact tools were submitted,
    /// and returns the collected `artifacts` object for `event["output"]["artifacts"]`.
    pub fn finalize(self) -> anyhow::Result<Map<String, Value>> {
        self.accept_handle.abort();
        let missing = self.missing_required_tools();
        if !missing.is_empty() {
            bail!(
                "agent finished turn without calling required artifact tool(s): {}",
                missing.join(", ")
            );
        }
        let guard = self
            .ctx
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(guard.artifacts.clone())
    }
}

fn resolve_bridge_launch_spec(addr: &str, token: &str) -> BridgeLaunchSpec {
    let mut env = BTreeMap::new();
    env.insert(MCP_BRIDGE_TOKEN_ENV.to_owned(), token.to_owned());

    if let Ok(explicit) = std::env::var("STARNESS_MCP_BRIDGE_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return BridgeLaunchSpec {
                command: trimmed.to_owned(),
                args: vec![
                    "mcp-bridge".to_owned(),
                    "--addr".to_owned(),
                    addr.to_owned(),
                ],
                env,
            };
        }
    }

    if let Some(starness_bin) = discover_starness_cli_binary() {
        return BridgeLaunchSpec {
            command: starness_bin.to_string_lossy().into_owned(),
            args: vec![
                "mcp-bridge".to_owned(),
                "--addr".to_owned(),
                addr.to_owned(),
            ],
            env,
        };
    }

    BridgeLaunchSpec {
        command: "python3".to_owned(),
        args: vec![
            "-u".to_owned(),
            "-c".to_owned(),
            PYTHON_STDIO_RELAY.to_owned(),
            addr.to_owned(),
        ],
        env,
    }
}

fn discover_starness_cli_binary() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let bin_name = if cfg!(windows) {
        "starness.exe"
    } else {
        "starness"
    };
    if current.file_name().and_then(|n| n.to_str()) == Some(bin_name) {
        return Some(current);
    }
    // Check sibling (e.g. `target/debug/starness`) or parent dir (when running inside `target/debug/deps/...`).
    let dir = current.parent()?;
    let sibling = dir.join(bin_name);
    if sibling.is_file() {
        return Some(sibling);
    }
    let parent_sibling = dir.parent()?.join(bin_name);
    if parent_sibling.is_file() {
        return Some(parent_sibling);
    }
    None
}

async fn handle_bridge_connection(stream: TcpStream, ctx: Arc<ServerContext>) -> anyhow::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // 1. Authenticate handshake line.
    let mut handshake_line = String::new();
    let n = reader.read_line(&mut handshake_line).await?;
    if n == 0 {
        return Ok(());
    }
    let handshake: Value = serde_json::from_str(handshake_line.trim())
        .context("invalid MCP bridge handshake JSON")?;
    let provided = handshake
        .get(HANDSHAKE_TOKEN_KEY)
        .and_then(Value::as_str)
        .unwrap_or("");
    if provided != ctx.token {
        bail!("MCP bridge token mismatch");
    }

    // 2. Process newline-delimited MCP JSON-RPC 2.0 messages.
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).await?;
        if bytes == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {err}"),
                    }
                });
                write_json_line(&mut write_half, &err_resp).await?;
                continue;
            }
        };

        if let Some(resp) = dispatch_mcp_jsonrpc(&msg, &ctx) {
            write_json_line(&mut write_half, &resp).await?;
        }
    }

    Ok(())
}

async fn write_json_line<W: AsyncWriteExt + Unpin>(writer: &mut W, val: &Value) -> anyhow::Result<()> {
    let mut encoded = serde_json::to_string(val)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

fn dispatch_mcp_jsonrpc(msg: &Value, ctx: &ServerContext) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no `id`) never produce a JSON-RPC response.
    let req_id = id?;

    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
            let negotiated = match client_ver {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => client_ver,
                _ => DEFAULT_MCP_PROTOCOL_VERSION,
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "starness",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        })),
        "tools/list" => {
            let tools: Vec<Value> = ctx
                .ordered_tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name(),
                        "description": t.description(),
                        "inputSchema": t.input_schema(),
                    })
                })
                .collect();
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": tools
                }
            }))
        }
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32602,
                        "message": "tools/call missing string `name` parameter",
                    }
                }));
            };
            let raw_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let args = if raw_args.is_null() {
                json!({})
            } else {
                raw_args
            };
            let call_result = execute_mcp_tool_call(tool_name, &args, ctx);
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": call_result,
            }))
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: `{other}`"),
            }
        })),
    }
}

fn execute_mcp_tool_call(tool_name: &str, args: &Value, ctx: &ServerContext) -> Value {
    let Some(tool) = ctx.tools_by_name.get(tool_name) else {
        let msg = format!("Unknown tool `{tool_name}`.");
        ctx.exec
            .report_progress(ProgressKind::ToolCall, format!("mcp `{tool_name}` -> {msg}"));
        return mcp_tool_text_result(msg, true);
    };

    match tool {
        CompiledAgentTool::Read {
            name,
            shape,
            schema_ctor,
            handler,
            ..
        } => match eval_read_tool(
            name,
            shape.as_ref(),
            schema_ctor.as_ref(),
            handler,
            args,
            &ctx.runtime_scope,
        ) {
            Ok(text) => {
                ctx.exec.report_progress(
                    ProgressKind::ToolCall,
                    format!("mcp read `{name}` -> ok ({} bytes)", text.len()),
                );
                mcp_tool_text_result(text, false)
            }
            Err(err) => {
                let msg = format!("Read tool `{name}` failed: {err:#}");
                ctx.exec.report_progress(
                    ProgressKind::ToolCall,
                    format!("mcp read `{name}` -> error: {msg}"),
                );
                mcp_tool_text_result(msg, true)
            }
        },
        CompiledAgentTool::Artifact {
            name,
            shape,
            schema_ctor,
            mode,
            validate,
            ..
        } => {
            if *mode == ArtifactMode::Once {
                let already = ctx
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .submitted
                    .contains(name);
                if already {
                    let msg = format!(
                        "Artifact `{name}` has `mode = \"once\"` and was already submitted in this turn."
                    );
                    ctx.exec.report_progress(
                        ProgressKind::ToolCall,
                        format!("mcp artifact `{name}` rejected: {msg}"),
                    );
                    return mcp_tool_text_result(msg, true);
                }
            }

            match eval_and_validate_artifact(
                name,
                shape,
                schema_ctor,
                validate.as_ref(),
                args,
                &ctx.runtime_scope,
            ) {
                Ok(artifact_json) => {
                    {
                        let mut guard = ctx.state.lock().unwrap_or_else(|p| p.into_inner());
                        guard.submitted.insert(name.clone());
                        match mode {
                            ArtifactMode::Replace | ArtifactMode::Once => {
                                guard.artifacts.insert(name.clone(), artifact_json.clone());
                            }
                            ArtifactMode::Append => {
                                let entry = guard
                                    .artifacts
                                    .entry(name.clone())
                                    .or_insert_with(|| Value::Array(Vec::new()));
                                if let Value::Array(items) = entry {
                                    items.push(artifact_json.clone());
                                }
                            }
                        }
                    }
                    ctx.exec.report_progress(
                        ProgressKind::Artifact,
                        json!({
                            "tool": name,
                            "mode": mode.as_str(),
                            "artifact": artifact_json,
                        })
                        .to_string(),
                    );
                    mcp_tool_text_result(format!("Artifact `{name}` validated and recorded."), false)
                }
                Err(err) => {
                    let msg = format!("Validation failed for `{name}`: {err:#}");
                    ctx.exec.report_progress(
                        ProgressKind::ToolCall,
                        format!("mcp artifact `{name}` rejected: {msg}"),
                    );
                    mcp_tool_text_result(msg, true)
                }
            }
        }
    }
}

fn eval_read_tool(
    tool_name: &str,
    shape: Option<&starness_ir::TypeShape>,
    schema_ctor: Option<&OwnedFrozenValue>,
    handler: &OwnedFrozenValue,
    args: &Value,
    scope: &ToolRuntimeScope,
) -> anyhow::Result<String> {
    starness_starlark::with_active_type_registry(&scope.type_registry, || {
        Module::with_temp_heap(|module| {
            let ctx_val = crate::alloc_context_on_heap(
                &module,
                scope.context_record_type.as_ref(),
                Some(&scope.type_registry),
                &scope.ctx_snapshot,
            )
            .map_err(|e| anyhow::anyhow!("context error in `{tool_name}`: {e}"))?;

            let call_args = match (schema_ctor, shape) {
                (Some(ctor), Some(s)) => {
                    let args_rec = instantiate_record_with_registry(
                        &module,
                        ctor,
                        s,
                        &scope.type_registry,
                        args,
                    )?;
                    vec![ctx_val, args_rec]
                }
                _ => vec![ctx_val],
            };

            // SAFETY: `module.frozen_heap()` retains a reference to `handler.owner()` for `'v`.
            let fn_val = unsafe { handler.owned_frozen_value(module.frozen_heap()) }.to_value();
            let mut eval = Evaluator::new(&module);
            let result = eval
                .eval_function(fn_val, &call_args, &[])
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;

            if let Some(s) = result.unpack_str() {
                return Ok(s.to_owned());
            }
            let json_val = result
                .to_json_value()
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            serde_json::to_string_pretty(&json_val).map_err(Into::into)
        })
    })
}

pub(crate) fn eval_and_validate_artifact(
    tool_name: &str,
    shape: &starness_ir::TypeShape,
    schema_ctor: &OwnedFrozenValue,
    validate: Option<&OwnedFrozenValue>,
    args: &Value,
    scope: &ToolRuntimeScope,
) -> anyhow::Result<Value> {
    starness_starlark::with_active_type_registry(&scope.type_registry, || {
        Module::with_temp_heap(|module| {
            let artifact_rec = instantiate_record_with_registry(
                &module,
                schema_ctor,
                shape,
                &scope.type_registry,
                args,
            )?;

            if let Some(validator_fn) = validate {
                let ctx_val = crate::alloc_context_on_heap(
                    &module,
                    scope.context_record_type.as_ref(),
                    Some(&scope.type_registry),
                    &scope.ctx_snapshot,
                )
                .map_err(|e| anyhow::anyhow!("context error in validator for `{tool_name}`: {e}"))?;

                // SAFETY: `module.frozen_heap()` retains a reference to `validator_fn.owner()` for `'v`.
                let fn_val =
                    unsafe { validator_fn.owned_frozen_value(module.frozen_heap()) }.to_value();
                let mut eval = Evaluator::new(&module);
                let verdict = eval
                    .eval_function(fn_val, &[ctx_val, artifact_rec], &[])
                    .map_err(|e| anyhow::anyhow!("{e:#}"))?;

                if !verdict.is_none() {
                    if let Some(err_msg) = verdict.unpack_str() {
                        if !err_msg.trim().is_empty() {
                            bail!("{err_msg}");
                        }
                    } else {
                        bail!(
                            "validator for `{tool_name}` must return `str | None`, got `{}`",
                            verdict.get_type()
                        );
                    }
                }
            }

            artifact_rec
                .to_json_value()
                .map_err(|e| anyhow::anyhow!("{e:#}"))
        })
    })
}

fn mcp_tool_text_result(text: String, is_error: bool) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": text,
            }
        ],
        "isError": is_error,
    })
}

/// Runs the `starness mcp-bridge --addr <ADDR>` stdio <-> TCP relay using `STARNESS_MCP_BRIDGE_TOKEN`.
pub async fn run_stdio_bridge(addr: &str, token: &str) -> anyhow::Result<()> {
    let stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("failed to connect MCP bridge to `{addr}`"))?;
    let (tcp_read, mut tcp_write) = stream.into_split();

    let handshake = json!({ HANDSHAKE_TOKEN_KEY: token });
    write_json_line(&mut tcp_write, &handshake).await?;

    let mut stdin_reader = BufReader::new(tokio::io::stdin());
    let mut tcp_reader = BufReader::new(tcp_read);
    let mut stdout = tokio::io::stdout();

    let stdin_to_tcp = async move {
        let mut line = String::new();
        loop {
            line.clear();
            let n = stdin_reader.read_line(&mut line).await?;
            if n == 0 {
                break;
            }
            tcp_write.write_all(line.as_bytes()).await?;
            tcp_write.flush().await?;
        }
        let _ = tcp_write.shutdown().await;
        Ok::<(), anyhow::Error>(())
    };

    let tcp_to_stdout = async move {
        let mut line = String::new();
        loop {
            line.clear();
            let n = tcp_reader.read_line(&mut line).await?;
            if n == 0 {
                break;
            }
            stdout.write_all(line.as_bytes()).await?;
            stdout.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    };

    tokio::select! {
        res = stdin_to_tcp => res?,
        res = tcp_to_stdout => res?,
    }

    Ok(())
}

// ============================================================================
// `@starness/mcp` Client Driver (`invoke_mcp` — STDIO & Streamable HTTP)
// ============================================================================

/// Executes a deterministic MCP `tools/call` invocation declared via `invoke_mcp(...)`.
pub async fn execute_mcp_client_call(
    exec: &ExecCtx,
    _ctx: Value,
    input: Value,
) -> anyhow::Result<Value> {
    let mut scrubber = crate::builtins::secrets::SecretScrubber::with_exec(exec);
    let res = execute_mcp_client_call_inner(exec, &input, &mut scrubber).await;
    scrubber.scrub_outcome(res)
}

async fn execute_mcp_client_call_inner(
    exec: &ExecCtx,
    input: &Value,
    scrubber: &mut crate::builtins::secrets::SecretScrubber,
) -> anyhow::Result<Value> {
    crate::builtins::child_isolation::register_daemon_token_redactions(scrubber);

    let obj = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("`@starness/mcp` input must be an object"))?;

    let server = obj
        .get("server")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("`@starness/mcp` input missing `server` record"))?;

    let server_id = server.get("id").and_then(Value::as_str).unwrap_or("mcp");
    let transport = server
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("STDIO");
    let timeout_ms = server
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(60_000);

    let tool_name = obj
        .get("tool")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("`invoke_mcp` `tool` must resolve to a non-empty `str`"))?;
    if tool_name.trim().is_empty() {
        bail!("`invoke_mcp` `tool` must not be empty");
    }

    let raw_args = obj.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let resolved_args = match raw_args {
        Value::Null => json!({}),
        Value::Object(_) => {
            crate::builtins::secrets::resolve_secrets_in_value(&raw_args, scrubber)?
        }
        other => bail!("`invoke_mcp` `arguments` must resolve to a dict/record, got `{other}`"),
    };

    let check_tool_error = obj
        .get("check_tool_error")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    exec.report_progress(
        ProgressKind::ToolCall,
        format!("mcp `{server_id}.{tool_name}` starting ({transport})"),
    );

    let raw_result = match transport.to_ascii_uppercase().as_str() {
        "STDIO" => {
            let resolved_envs = crate::builtins::secrets::resolve_secret_string_map(
                server.get("env").and_then(Value::as_object),
                scrubber,
            )?;
            tokio::time::timeout(
                std::time::Duration::from_millis(timeout_ms),
                call_stdio_mcp_server(exec, server, &resolved_envs, tool_name, &resolved_args),
            )
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "MCP server `{server_id}` (`{tool_name}`) timed out after {timeout_ms}ms"
                )
            })??
        }
        "HTTP" => {
            let resolved_headers = crate::builtins::secrets::resolve_secret_string_map(
                server.get("headers").and_then(Value::as_object),
                scrubber,
            )?;
            tokio::time::timeout(
                std::time::Duration::from_millis(timeout_ms),
                call_http_mcp_server(
                    exec,
                    server,
                    &resolved_headers,
                    tool_name,
                    &resolved_args,
                    timeout_ms,
                ),
            )
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "HTTP MCP server `{server_id}` (`{tool_name}`) timed out after {timeout_ms}ms"
                )
            })??
        }
        other => bail!("unsupported MCP transport `{other}` (expected `STDIO` or `HTTP`)"),
    };

    let normalized = normalize_mcp_call_result(tool_name, &raw_result);
    let is_error = normalized["is_error"].as_bool().unwrap_or(false);

    if is_error {
        let err_text = normalized["text"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("MCP tool returned `isError: true`");
        exec.report_progress(
            ProgressKind::ToolCall,
            format!("mcp `{server_id}.{tool_name}` -> error: {err_text}"),
        );
        if check_tool_error {
            bail!("MCP tool `{server_id}.{tool_name}` failed: {err_text}");
        }
    } else {
        exec.report_progress(
            ProgressKind::ToolCall,
            format!("mcp `{server_id}.{tool_name}` -> ok"),
        );
    }

    Ok(normalized)
}

#[derive(Clone)]
struct StarnessMcpClientHandler {
    exec: ExecCtx,
}

impl rmcp::ClientHandler for StarnessMcpClientHandler {
    fn get_info(&self) -> rmcp::model::ClientConfig {
        let mut info = rmcp::model::ClientConfig::default();
        info.client_info = rmcp::model::Implementation::new("starness", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn on_progress(
        &self,
        params: rmcp::model::ProgressNotificationParam,
        _context: rmcp::service::NotificationContext<rmcp::RoleClient>,
    ) {
        if let Ok(encoded) = serde_json::to_string(&params) {
            self.exec.report_progress(ProgressKind::Log, encoded);
        }
    }
}

async fn call_stdio_mcp_server(
    exec: &ExecCtx,
    server: &Map<String, Value>,
    resolved_envs: &indexmap::IndexMap<String, secrecy::SecretString>,
    tool_name: &str,
    arguments: &Value,
) -> anyhow::Result<Value> {
    use rmcp::ServiceExt;
    use rmcp::model::CallToolRequestParams;
    use rmcp::transport::TokioChildProcess;
    use secrecy::ExposeSecret;

    let command_prog = server
        .get("command")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("STDIO McpServer missing `command`"))?;

    let args: Vec<String> = server
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let privileges = crate::builtins::child_isolation::ChildPrivilegeConfig::from_process_env()?;
    let mut cmd = tokio::process::Command::new(command_prog);
    // Strip daemon-only credentials and drop child UID/GID before applying explicit server env
    // so external stdio MCP servers cannot access host daemon tokens.
    crate::builtins::child_isolation::apply_child_isolation(&mut cmd, privileges)?;
    cmd.args(&args);

    if let Some(cwd) = server
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        cmd.current_dir(cwd);
    }
    for (k, vs) in resolved_envs {
        cmd.env(k, vs.expose_secret());
    }

    let transport = TokioChildProcess::new(cmd)
        .with_context(|| format!("failed to spawn MCP server `{command_prog}`"))?;

    let client = StarnessMcpClientHandler { exec: exec.clone() }
        .serve(transport)
        .await
        .with_context(|| format!("MCP stdio handshake failed for `{command_prog}`"))?;

    let mut params = CallToolRequestParams::new(tool_name.to_owned());
    if let Some(arg_map) = arguments.as_object() {
        params = params.with_arguments(arg_map.clone());
    }

    let call_res = client
        .call_tool(params)
        .await
        .with_context(|| format!("MCP `tools/call` (`{tool_name}`) failed"))?;

    let _ = client.cancel().await;
    serde_json::to_value(&call_res).context("failed serializing MCP `tools/call` result")
}

async fn call_http_mcp_server(
    exec: &ExecCtx,
    server: &Map<String, Value>,
    custom_headers: &indexmap::IndexMap<String, secrecy::SecretString>,
    tool_name: &str,
    arguments: &Value,
    timeout_ms: u64,
) -> anyhow::Result<Value> {
    use http::header::{HeaderName, HeaderValue};
    use rmcp::ServiceExt;
    use rmcp::model::CallToolRequestParams;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::auth::AuthClient;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use secrecy::ExposeSecret;

    let url = server
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("HTTP McpServer missing `url`"))?;

    let reqwest_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .build()
        .context("failed building HTTP MCP client")?;

    let mut has_explicit_auth = false;
    let mut header_map = HashMap::with_capacity(custom_headers.len());
    for (k, vs) in custom_headers {
        if k.eq_ignore_ascii_case("authorization") {
            has_explicit_auth = true;
        }
        let name = HeaderName::from_bytes(k.as_bytes())
            .with_context(|| format!("invalid HTTP MCP header name `{k}`"))?;
        let val = HeaderValue::from_str(vs.expose_secret())
            .with_context(|| format!("invalid HTTP MCP header value for `{k}`"))?;
        header_map.insert(name, val);
    }

    let mut config = StreamableHttpClientTransportConfig::with_uri(url);
    if !header_map.is_empty() {
        config = config.custom_headers(header_map);
    }

    let mut params = CallToolRequestParams::new(tool_name.to_owned());
    if let Some(arg_map) = arguments.as_object() {
        params = params.with_arguments(arg_map.clone());
    }

    let oauth_opt = if has_explicit_auth {
        None
    } else {
        crate::mcp_auth::maybe_build_oauth_manager(url, exec).await?
    };

    let call_res = if let Some(auth_manager) = oauth_opt {
        let auth_client = AuthClient::new(reqwest_client, auth_manager);
        let transport = StreamableHttpClientTransport::with_client(auth_client, config);
        let client = StarnessMcpClientHandler { exec: exec.clone() }
            .serve(transport)
            .await
            .with_context(|| format!("HTTP MCP (OAuth) handshake failed for `{url}`"))?;
        let res = client
            .call_tool(params)
            .await
            .with_context(|| format!("HTTP MCP (OAuth) `tools/call` (`{tool_name}`) failed"))?;
        let _ = client.cancel().await;
        res
    } else {
        let transport = StreamableHttpClientTransport::with_client(reqwest_client, config);
        let client = StarnessMcpClientHandler { exec: exec.clone() }
            .serve(transport)
            .await
            .with_context(|| format!("HTTP MCP handshake failed for `{url}`"))?;
        let res = client
            .call_tool(params)
            .await
            .with_context(|| format!("HTTP MCP `tools/call` (`{tool_name}`) failed"))?;
        let _ = client.cancel().await;
        res
    };

    serde_json::to_value(&call_res).context("failed serializing HTTP MCP `tools/call` result")
}

fn normalize_mcp_call_result(tool_name: &str, result: &Value) -> Value {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let structured = result
        .get("structuredContent")
        .cloned()
        .unwrap_or(Value::Null);

    let mut text_parts = Vec::new();
    let mut text_content = Vec::with_capacity(content.len());
    let mut media_parts = Vec::new();
    for item in content {
        if let Some(t) = item.get("text").and_then(Value::as_str) {
            text_parts.push(t.to_owned());
            text_content.push(item);
        } else if item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind != "text")
        {
            media_parts.push(item);
        } else {
            text_content.push(item);
        }
    }
    let joined_text = text_parts.join("\n");
    let trimmed = joined_text.trim();

    let data = if !structured.is_null() {
        structured.clone()
    } else if !trimmed.is_empty() {
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            serde_json::from_str::<Value>(trimmed)
                .unwrap_or_else(|_| Value::String(joined_text.clone()))
        } else {
            Value::String(joined_text.clone())
        }
    } else {
        Value::Null
    };

    json!({
        "tool": tool_name,
        "is_error": is_error,
        "text": joined_text,
        "data": data,
        "content": text_content,
        "media_parts": media_parts,
        "structured_content": structured,
    })
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;

    use super::*;
    use crate::exec_ctx::InvokeMeta;
    use crate::trace::{TraceEvent, TraceHub};

    #[tokio::test]
    async fn local_mcp_bridge_propagates_exec_ctx_across_spawn_and_scrubs_secrets() {
        let src = r#"
load("@starness/acp", "acp_agent", "artifact_tool", "invoke_agent")

Note = record(text = str)
S = state_space("work", "done")
chart = statechart(
    id = "mcp_bridge_ctx_test",
    initial = S.work,
    states = {
        S.work: state(
            invoke = invoke_agent(
                agent = acp_agent(id = "dummy", command = "echo", args = ["unused"]),
                prompt = "hi",
                tools = [artifact_tool("submit_note", schema = Note, required = True)],
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("mcp_bridge.star", src, Some("chart"))
            .expect("chart with artifact_tool compiles");
        assert!(!chart.tools.is_empty(), "expected compiled tool slot");

        let raw_secret = "mcp_bridge_secret_44556677";
        let hub = Arc::new(TraceHub::new(
            "mcp_bridge_ctx_test",
            std::collections::HashMap::new(),
        ));
        let meta = InvokeMeta {
            invoke_id: "inv_mcp_1".to_owned(),
            state: "work".to_owned(),
            src: "__starness_builtin_acp__".to_owned(),
            ordinal: 0,
            branch_name: None,
        };
        let scope = ToolRuntimeScope {
            tools: Arc::new(chart.tools.clone()),
            type_registry: Arc::new(chart.type_registry.clone()),
            context_record_type: chart.context_record_type.clone(),
            ctx_snapshot: chart.ir.context.clone(),
        };
        let exec = ExecCtx::new(Some(Arc::clone(&hub)), Some(meta)).with_tools(Some(scope));
        exec.register_secret_redaction(SecretString::from(raw_secret.to_owned()), "<secret:api_key>");

        let server = TurnMcpServer::start_if_configured(&exec, &json!({ "tools": [0] }))
            .await
            .expect("start bridge")
            .expect("bridge should start when tools configured");

        // Extract bound TCP address and handshake token from the bridge launch spec.
        let spec = server.launch_spec();
        let token = spec
            .env
            .get(MCP_BRIDGE_TOKEN_ENV)
            .cloned()
            .expect("bridge token in env");
        assert!(
            !spec.args.iter().any(|a| a == "--token" || a.contains(&token)),
            "bridge token leaked into process args: {:?}",
            spec.args
        );
        let args = &spec.args;
        let addr = if let Some(addr_pos) = args.iter().position(|a| a == "--addr") {
            args[addr_pos + 1].clone()
        } else {
            args.last().expect("relay addr arg").clone()
        };

        // Connect over TCP from a client task, crossing the `tokio::spawn` boundary in `handle_bridge_connection`.
        let client_resp = tokio::spawn(async move {
            let stream = TcpStream::connect(&addr).await.expect("connect to MCP bridge");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);

            write_json_line(
                &mut write_half,
                &json!({ HANDSHAKE_TOKEN_KEY: token }),
            )
            .await
            .expect("write handshake");

            write_json_line(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "submit_note",
                        "arguments": { "text": format!("token={raw_secret}") }
                    }
                }),
            )
            .await
            .expect("write tools/call");

            let mut resp_line = String::new();
            reader.read_line(&mut resp_line).await.expect("read tools/call resp");
            serde_json::from_str::<Value>(resp_line.trim()).expect("valid JSON-RPC response")
        })
        .await
        .expect("client task join");

        assert_eq!(client_resp["id"], 1);
        assert_eq!(client_resp["result"]["isError"], false, "unexpected resp: {client_resp}");

        let history = hub.history();
        let progress_events: Vec<_> = history
            .iter()
            .filter_map(|rec| match &rec.event {
                TraceEvent::ServiceProgress {
                    invoke_id,
                    state,
                    src,
                    stream,
                    chunk,
                } => Some((
                    invoke_id.as_str(),
                    state.as_str(),
                    src.as_str(),
                    *stream,
                    chunk.as_str(),
                )),
                _ => None,
            })
            .collect();
        assert!(
            progress_events.iter().any(|(inv, st, src_val, kind, chunk)| {
                *inv == "inv_mcp_1"
                    && *st == "work"
                    && *src_val == "__starness_builtin_acp__"
                    && *kind == ProgressKind::Artifact
                    && chunk.contains("<secret:api_key>")
            }),
            "expected scrubbed Artifact ServiceProgress on parent TraceHub, got: {progress_events:?}"
        );

        let trace_str = serde_json::to_string(&history).unwrap();
        assert!(
            !trace_str.contains(raw_secret),
            "raw secret leaked in TraceEvents: {trace_str}"
        );

        let artifacts = server.finalize().expect("required artifact should be collected");
        assert!(artifacts.contains_key("submit_note"));
    }

    #[test]
    fn bridge_launch_spec_keeps_token_out_of_process_args_and_configs() {
        let token = "sc-secret-token-xyz";
        let spec = resolve_bridge_launch_spec("127.0.0.1:4321", token);

        assert_eq!(
            spec.env.get(MCP_BRIDGE_TOKEN_ENV).map(String::as_str),
            Some(token)
        );
        assert!(
            !spec.args.iter().any(|a| a == "--token" || a.contains(token)),
            "raw token must never appear in args: {:?}",
            spec.args
        );

        let claude_cfg = spec.to_claude_mcp_config_json();
        assert!(!claude_cfg.contains(token), "raw token leaked in Claude config: {claude_cfg}");
        assert!(claude_cfg.contains("${STARNESS_MCP_BRIDGE_TOKEN}"));

        let codex_args = spec.to_codex_cli_args();
        assert!(
            !codex_args.iter().any(|a| a.contains(token)),
            "raw token leaked in Codex args: {codex_args:?}"
        );
        assert!(
            codex_args
                .iter()
                .any(|a| a == "mcp_servers.starness.env_vars=[\"STARNESS_MCP_BRIDGE_TOKEN\"]")
        );

        let acp_srv = spec.to_acp_mcp_server();
        assert_eq!(
            acp_srv["env"],
            json!([{ "name": MCP_BRIDGE_TOKEN_ENV, "value": token }])
        );
        assert!(
            !acp_srv["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a.as_str().is_some_and(|s| s == "--token" || s.contains(token)))
        );
    }

    #[tokio::test]
    async fn turn_mcp_server_rejects_wrong_bridge_token_and_accepts_python_relay_env() {
        let src = r#"
load("@starness/acp", "acp_agent", "artifact_tool", "invoke_agent")
Note = record(text = str)
S = state_space("work", "done")
chart = statechart(
    id = "mcp_token_auth_test",
    initial = S.work,
    states = {
        S.work: state(
            invoke = invoke_agent(
                agent = acp_agent(id = "a", command = "mock-acp"),
                prompt = "hi",
                tools = [artifact_tool("submit_note", schema = Note, required = True)],
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("mcp_token_auth_test.star", src, None)
            .expect("compile chart");
        let hub = Arc::new(crate::trace::TraceHub::new("mcp_token_auth_test", HashMap::new()));
        let scope = ToolRuntimeScope {
            tools: Arc::new(chart.tools.clone()),
            type_registry: Arc::new(chart.type_registry.clone()),
            context_record_type: chart.context_record_type.clone(),
            ctx_snapshot: chart.ir.context.clone(),
        };
        let exec = ExecCtx::new(Some(Arc::clone(&hub)), None).with_tools(Some(scope));
        let server = TurnMcpServer::start_if_configured(&exec, &json!({ "tools": [0] }))
            .await
            .expect("start mcp server")
            .expect("some server");

        let spec = server.launch_spec();
        let addr = if let Some(pos) = spec.args.iter().position(|a| a == "--addr") {
            spec.args[pos + 1].clone()
        } else {
            spec.args.last().expect("addr arg").clone()
        };

        // 1. Wrong token handshake must be rejected with no tool response.
        let bad_stream = TcpStream::connect(&addr).await.expect("connect");
        let (read_half, mut write_half) = bad_stream.into_split();
        let mut reader = BufReader::new(read_half);
        write_json_line(
            &mut write_half,
            &json!({ HANDSHAKE_TOKEN_KEY: "wrong-token" }),
        )
        .await
        .expect("write bad handshake");
        let _ = write_json_line(
            &mut write_half,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap_or(0);
        assert_eq!(n, 0, "expected closed stream on bad token, got: {line}");

        // 2. Python stdio relay with STARNESS_MCP_BRIDGE_TOKEN env var succeeds end-to-end.
        let has_python = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if has_python {
            let token = spec
                .env
                .get(MCP_BRIDGE_TOKEN_ENV)
                .expect("bridge token in env")
                .clone();
            let mut child = tokio::process::Command::new("python3")
                .arg("-c")
                .arg(PYTHON_STDIO_RELAY)
                .arg(&addr)
                .env(MCP_BRIDGE_TOKEN_ENV, &token)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("spawn python relay");
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let req = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "submit_note", "arguments": {"text": "via-relay"}}
            });
            stdin
                .write_all(format!("{req}\n").as_bytes())
                .await
                .expect("write rpc");
            stdin.flush().await.expect("flush rpc");
            let mut resp_line = String::new();
            stdout.read_line(&mut resp_line).await.expect("read rpc");
            let resp: Value = serde_json::from_str(resp_line.trim()).expect("parse rpc");
            assert_eq!(resp["result"]["isError"], false, "unexpected relay resp: {resp}");
            drop(stdin);
            let _ = child.wait().await;

            let artifacts = server.finalize().expect("artifact collected via relay");
            assert!(artifacts.contains_key("submit_note"));
        }
    }

    #[test]
    fn normalize_mcp_call_result_preserves_scalar_text_and_media_parts() {
        for raw in ["42", "true", "null"] {
            let res = json!({
                "content": [{ "type": "text", "text": raw }],
                "isError": false
            });
            let norm = normalize_mcp_call_result("echo", &res);
            assert_eq!(norm["data"], Value::String(raw.to_owned()), "raw={raw}: {norm}");
            assert_eq!(norm["text"], raw);
            assert_eq!(norm["media_parts"], json!([]));
        }

        let image_part = json!({
            "type": "image",
            "data": "iVBORw0KGgo=",
            "mimeType": "image/png"
        });
        let resource_part = json!({
            "type": "resource",
            "resource": {
                "uri": "file:///tmp/report.pdf",
                "mimeType": "application/pdf",
                "blob": "JVBERi0="
            }
        });
        let mixed = json!({
            "content": [
                { "type": "text", "text": "{\"status\":\"ok\",\"count\":2}" },
                image_part,
                resource_part
            ],
            "isError": false
        });
        let norm = normalize_mcp_call_result("inspect", &mixed);
        assert_eq!(norm["data"], json!({ "status": "ok", "count": 2 }));
        assert_eq!(norm["media_parts"], json!([image_part, resource_part]));
        assert_eq!(
            norm["content"].as_array().unwrap().len(),
            1,
            "media items should not be duplicated across content and media_parts"
        );
    }
}
