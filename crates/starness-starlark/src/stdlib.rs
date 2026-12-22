//! Built-in `@starness/*` virtual Starlark modules shipped with the engine.

use starness_ir::BuiltinService;

/// Built-in runtime service identifier for `@starness/http`.
pub const BUILTIN_HTTP_SERVICE: &str = BuiltinService::Http.service_name();

/// Built-in runtime service identifier for `@starness/exec`.
pub const BUILTIN_EXEC_SERVICE: &str = BuiltinService::Exec.service_name();

/// Built-in runtime service identifier for `@starness/acp`.
pub const BUILTIN_ACP_SERVICE: &str = BuiltinService::Acp.service_name();

/// Built-in runtime service identifier for `@starness/mcp` (client).
pub const BUILTIN_MCP_SERVICE: &str = BuiltinService::Mcp.service_name();

/// Built-in runtime service identifier for `@starness/decide` (`decision-rs`).
pub const BUILTIN_DECIDE_SERVICE: &str = BuiltinService::Decide.service_name();

/// Built-in runtime service identifier for `@starness/llm` (`genai`).
pub const BUILTIN_LLM_SERVICE: &str = BuiltinService::Llm.service_name();

/// Built-in runtime service identifier for the prelude `invoke_all` fan-out driver.
pub const BUILTIN_BATCH_SERVICE: &str = BuiltinService::Batch.service_name();

/// Built-in runtime service identifier for child `StateChart` invocation (`invoke_statechart` / `@starness/statechart`).
pub const BUILTIN_STATECHART_SERVICE: &str = BuiltinService::Statechart.service_name();

/// Built-in runtime service identifier for `@starness/clock`.
pub const BUILTIN_CLOCK_SERVICE: &str = BuiltinService::Clock.service_name();

/// Virtual Starlark module source for `@starness/clock`.
pub const CLOCK_MODULE_ID: &str = "@starness/clock.star";
pub const CLOCK_MODULE_SOURCE: &str = r#"
ClockResult = record(
    epoch_ms = int,
    rfc3339 = str,
    tz = str,
)

def _is_ascii_digits(s: str) -> bool:
    for i in range(len(s)):
        if s[i] not in "0123456789":
            return False
    return len(s) > 0

def _validate_tz_offset(tz: str):
    t = tz.strip()
    if t == "" or t.upper() == "UTC" or t.upper() == "Z":
        return
    if not (t.startswith("+") or t.startswith("-")):
        fail("invoke_clock: unsupported timezone `" + tz + "` (expected `UTC`, `Z`, or fixed offset `+HH:MM`/`-HH:MM`)")
    rest = t[1:]
    if ":" in rest:
        parts = rest.split(":")
        if len(parts) != 2:
            fail("invoke_clock: invalid timezone offset `" + tz + "` (expected `+HH:MM`/`-HH:MM`)")
        hh, mm = parts[0], parts[1]
    elif len(rest) == 4 and _is_ascii_digits(rest):
        hh, mm = rest[:2], rest[2:]
    else:
        fail("invoke_clock: invalid timezone offset `" + tz + "` (expected `+HH:MM`/`-HH:MM`)")
    if len(hh) != 2 or len(mm) != 2 or not _is_ascii_digits(hh) or not _is_ascii_digits(mm):
        fail("invoke_clock: invalid timezone offset `" + tz + "` (expected two-digit ASCII hours and minutes)")
    h = int(hh)
    m = int(mm)
    if h < 0 or h > 23 or m < 0 or m > 59:
        fail("invoke_clock: timezone offset `" + tz + "` out of range (hours 00..23, minutes 00..59)")

def invoke_clock(
    id: str | None = None,
    tz = "UTC",
    on_done = None,
    on_error = None,
) -> Invoke:
    if type(tz) == "string":
        _validate_tz_offset(tz)
        inp = {"tz": tz}
    elif type(tz) == "function":
        inp = lambda ctx: {"tz": tz(ctx)}
    else:
        fail("invoke_clock: `tz` must be a string or `lambda ctx: ...` callable")
    return invoke(
        src = "__starness_builtin_clock__",
        id = id,
        input = inp,
        on_done = on_done,
        on_error = on_error,
    )

def clock_result(event: dict) -> ClockResult:
    out = event.get("output") if "output" in event else event
    if type(out) != "dict":
        fail("clock_result: event missing `output` dict")
    return ClockResult(
        epoch_ms = int(out.get("epoch_ms", 0)),
        rfc3339 = str(out.get("rfc3339", "")),
        tz = str(out.get("tz", "UTC")),
    )
"#;

/// Virtual Starlark module source for `@starness/statechart`.
pub const STATECHART_MODULE_ID: &str = "@starness/statechart.star";
pub const STATECHART_MODULE_SOURCE: &str = r#"
invoke_statechart = __starness_invoke_statechart__
statechart_spec = __starness_statechart_spec__
statechart_output = __starness_statechart_output__
statechart_final_state = __starness_statechart_final_state__

TokenUsage = record(
    input_tokens = field(int, 0),
    output_tokens = field(int, 0),
    cache_read_tokens = field(int | None, None),
    cache_write_tokens = field(int | None, None),
    reasoning_tokens = field(int | None, None),
    total_tokens = field(int, 0),
)

UsageTotals = record(
    tokens = field(TokenUsage, TokenUsage()),
    metered_cost_usd = field(float, 0.0),
    equivalent_cost_usd = field(float, 0.0),
    calls = field(int, 0),
    unpriced_calls = field(int, 0),
)

StateChartUsage = record(
    totals = field(UsageTotals, UsageTotals()),
    by_state = field(dict[str, UsageTotals], {}),
    by_model = field(dict[str, UsageTotals], {}),
    budget_exceeded = field(bool, False),
    budget_exceeded_reason = field(str | None, None),
    calls = field(list[dict[str, typing.Any]], []),
)

def _unwrap_statechart_payload(event: dict) -> dict:
    out = event.get("output")
    if type(out) == "dict" and "final_state" in out:
        return out
    return event

def _opt_int(val) -> int | None:
    if val == None:
        return None
    return int(val)

def _parse_token_usage(raw) -> TokenUsage:
    if type(raw) != "dict":
        return TokenUsage()
    return TokenUsage(
        input_tokens = int(raw.get("input_tokens", 0)),
        output_tokens = int(raw.get("output_tokens", 0)),
        cache_read_tokens = _opt_int(raw.get("cache_read_tokens")),
        cache_write_tokens = _opt_int(raw.get("cache_write_tokens")),
        reasoning_tokens = _opt_int(raw.get("reasoning_tokens")),
        total_tokens = int(raw.get("total_tokens", 0)),
    )

def _parse_usage_totals(raw) -> UsageTotals:
    if type(raw) != "dict":
        return UsageTotals()
    return UsageTotals(
        tokens = _parse_token_usage(raw.get("tokens")),
        metered_cost_usd = float(raw.get("metered_cost_usd", 0.0)),
        equivalent_cost_usd = float(raw.get("equivalent_cost_usd", 0.0)),
        calls = int(raw.get("calls", 0)),
        unpriced_calls = int(raw.get("unpriced_calls", 0)),
    )

def _parse_totals_map(raw) -> dict[str, UsageTotals]:
    if type(raw) != "dict":
        return {}
    return {str(k): _parse_usage_totals(v) for k, v in raw.items()}

def statechart_usage(event: dict) -> StateChartUsage:
    payload = _unwrap_statechart_payload(event)
    raw = payload.get("usage")
    if type(raw) != "dict":
        return StateChartUsage()
    reason = raw.get("budget_exceeded_reason")
    raw_calls = raw.get("calls")
    return StateChartUsage(
        totals = _parse_usage_totals(raw.get("totals")),
        by_state = _parse_totals_map(raw.get("by_state")),
        by_model = _parse_totals_map(raw.get("by_model")),
        budget_exceeded = bool(raw.get("budget_exceeded", False)),
        budget_exceeded_reason = None if reason == None else str(reason),
        calls = raw_calls if type(raw_calls) == "list" else [],
    )

def statechart_duration_ms(event: dict) -> int:
    payload = _unwrap_statechart_payload(event)
    val = payload.get("duration_ms")
    return 0 if val == None else int(val)
"#;

/// Virtual Starlark module source for `@starness/secrets`.
pub const SECRETS_MODULE_ID: &str = "@starness/secrets.star";
pub const SECRETS_MODULE_SOURCE: &str = r#"
SecretSource = enum("env", "file", "keychain")

secret = __starness_secret__
"#;

/// Virtual Starlark module source for `@starness/http`.
pub const HTTP_MODULE_ID: &str = "@starness/http.star";
pub const HTTP_MODULE_SOURCE: &str = r#"
HttpMethod = enum("GET", "POST", "PUT", "PATCH", "DELETE", "HEAD")

HttpRequest = record(
    method = str,
    url = str | list[str | Secret],
    headers = field(dict[str, str | Secret], {}),
    query = field(dict[str, str | Secret], {}),
    json = field(typing.Any, None),
    body = field(str | Secret | list[str | Secret] | None, None),
    timeout_ms = field(int, 30000),
)

def http_request(
    *,
    url: str | list[str | Secret],
    method: HttpMethod | str = "GET",
    headers: dict[str, str | Secret] = {},
    query: dict[str, str | Secret] = {},
    json = None,
    body: str | Secret | list[str | Secret] | None = None,
    timeout_ms: int = 30000,
) -> HttpRequest:
    method_str = method.value if type(method) == "enum" else str(method)
    if timeout_ms <= 0:
        fail("http_request `timeout_ms` must be > 0")
    return HttpRequest(
        method = method_str,
        url = url,
        headers = headers,
        query = query,
        json = json,
        body = body,
        timeout_ms = timeout_ms,
    )

def invoke_http(
    *,
    request: HttpRequest | typing.Callable[[typing.Any], HttpRequest],
    id: str | None = None,
    on_done = None,
    on_error = None,
) -> Invoke:
    return invoke(
        src = "__starness_builtin_http__",
        id = id,
        input = request,
        on_done = on_done,
        on_error = on_error,
    )
"#;

/// Virtual Starlark module source for `@starness/exec`.
pub const EXEC_MODULE_ID: &str = "@starness/exec.star";
pub const EXEC_MODULE_SOURCE: &str = r#"
ExecSpec = record(
    cmd = list[str],
    cwd = field(str | None, None),
    env = field(dict[str, str | Secret], {}),
    stdin = field(str | None, None),
    timeout_ms = field(int, 60000),
    check = field(bool, True),
)

def exec_spec(
    *,
    cmd: list[str],
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    stdin: str | None = None,
    timeout_ms: int = 60000,
    check: bool = True,
) -> ExecSpec:
    if len(cmd) == 0:
        fail("exec_spec `cmd` must contain at least one program argument")
    if timeout_ms <= 0:
        fail("exec_spec `timeout_ms` must be > 0")
    return ExecSpec(
        cmd = cmd,
        cwd = cwd,
        env = env,
        stdin = stdin,
        timeout_ms = timeout_ms,
        check = check,
    )

ExecResult = record(
    code = int,
    stdout = str,
    stderr = str,
    ok = bool,
)

def exec_result(event: dict) -> ExecResult:
    out = event.get("output") if "output" in event else event
    if type(out) != "dict":
        fail("exec_result: event missing `output` dict")
    code = int(out.get("code", 0))
    return ExecResult(
        code = code,
        stdout = str(out.get("stdout", "")),
        stderr = str(out.get("stderr", "")),
        ok = bool(out.get("ok", code == 0)),
    )

def invoke_cmd(
    *,
    cmd: list[str] | ExecSpec | typing.Callable[[typing.Any], list[str] | ExecSpec],
    id: str | None = None,
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    stdin: str | None = None,
    timeout_ms: int = 60000,
    check: bool = True,
    on_done = None,
    on_error = None,
) -> Invoke:
    spec_or_fn = (
        exec_spec(
            cmd = cmd,
            cwd = cwd,
            env = env,
            stdin = stdin,
            timeout_ms = timeout_ms,
            check = check,
        )
        if type(cmd) == "list"
        else cmd
    )
    return invoke(
        src = "__starness_builtin_exec__",
        id = id,
        input = spec_or_fn,
        on_done = on_done,
        on_error = on_error,
    )
"#;

/// Virtual Starlark module source for `@starness/pricing` (shared billing and pricing schema).
pub const PRICING_MODULE_ID: &str = "@starness/pricing.star";
pub const PRICING_MODULE_SOURCE: &str = r#"
BillingMode = enum("auto", "api", "subscription", "local")

ModelPricing = record(
    input_per_million = float,
    output_per_million = float,
    cache_read_per_million = field(float | None, None),
    cache_write_per_million = field(float | None, None),
)

def model_pricing(
    *,
    input_per_million: float | int,
    output_per_million: float | int,
    cache_read_per_million: float | int | None = None,
    cache_write_per_million: float | int | None = None,
) -> ModelPricing:
    inp = float(input_per_million)
    out = float(output_per_million)
    if inp < 0.0 or out < 0.0:
        fail("model_pricing rates must be >= 0.0")
    cr = float(cache_read_per_million) if cache_read_per_million != None else None
    cw = float(cache_write_per_million) if cache_write_per_million != None else None
    if cr != None and cr < 0.0:
        fail("model_pricing `cache_read_per_million` must be >= 0.0")
    if cw != None and cw < 0.0:
        fail("model_pricing `cache_write_per_million` must be >= 0.0")
    return ModelPricing(
        input_per_million = inp,
        output_per_million = out,
        cache_read_per_million = cr,
        cache_write_per_million = cw,
    )

def normalize_billing(billing: BillingMode | str) -> str:
    raw = str(billing.value) if type(billing) == "enum" else str(billing).lower()
    if raw not in ["auto", "api", "subscription", "local"]:
        fail("`billing` must be one of `auto`, `api`, `subscription`, or `local`, got `" + raw + "`")
    return raw
"#;

/// Virtual Starlark module source for `@starness/acp` (also aliased as `@starness/agents`).
pub const ACP_MODULE_ID: &str = "@starness/acp.star";
pub const ACP_MODULE_SOURCE: &str = r#"
load("@starness/pricing", "BillingMode", "ModelPricing", "model_pricing", _normalize_billing = "normalize_billing")

AgentProtocol = enum("ACP", "CLAUDE_CLI", "CODEX_CLI", "AGY_CLI")
ArtifactMode = enum("replace", "append", "once")

artifact_tool = __starness_artifact_tool__
read_tool = __starness_read_tool__
artifact = __starness_artifact__
artifact_list = __starness_artifact_list__

AcpAgent = record(
    id = str,
    protocol = field(str, "ACP"),
    command = str,
    args = field(list[str], []),
    model = field(str, ""),
    cwd = field(str | None, None),
    env = field(dict[str, str | Secret], {}),
    config = field(dict[str, str], {}),
    timeout_ms = field(int, 300000),
    billing = field(str, "auto"),
    pricing = field(ModelPricing | dict | None, None),
)

def acp_agent(
    *,
    id: str,
    command: str,
    args: list[str] = [],
    model: str = "",
    protocol: AgentProtocol | str = "ACP",
    permission_mode: str = "",
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    config: dict[str, str] = {},
    timeout_ms: int = 300000,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> AcpAgent:
    if id == "":
        fail("acp_agent `id` must not be empty")
    if command == "":
        fail("acp_agent `command` must not be empty")
    if timeout_ms <= 0:
        fail("acp_agent `timeout_ms` must be > 0")
    proto_str = protocol.value if type(protocol) == "enum" else str(protocol)
    merged_cfg = dict(config)
    if permission_mode != "":
        merged_cfg["permission_mode"] = permission_mode
    return AcpAgent(
        id = id,
        protocol = proto_str,
        command = command,
        args = args,
        model = model,
        cwd = cwd,
        env = env,
        config = merged_cfg,
        timeout_ms = timeout_ms,
        billing = _normalize_billing(billing),
        pricing = pricing,
    )

def agy_agent(
    *,
    id: str = "agy",
    command: str = "agy",
    args: list[str] | None = None,
    model: str = "",
    sandbox: str = "",
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    config: dict[str, str] = {},
    timeout_ms: int = 300000,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> AcpAgent:
    # `sandbox = "read-only"` runs headless `agy -p` (OS sandbox + deny writes/shell/MCP) instead of
    # `agy acp`; the single `artifact_tool` is filled from `--json-schema` structured output.
    if sandbox not in ["", "read-only"]:
        fail("agy_agent `sandbox` must be \"\" or \"read-only\", got `" + sandbox + "`")
    merged_cfg = dict(config)
    if sandbox != "":
        merged_cfg["sandbox"] = sandbox
    return acp_agent(
        id = id,
        protocol = AgentProtocol.AGY_CLI if sandbox != "" else AgentProtocol.ACP,
        command = command,
        args = args if args != None else ([] if sandbox != "" else ["acp"]),
        model = model,
        cwd = cwd,
        env = env,
        config = merged_cfg,
        timeout_ms = timeout_ms,
        billing = billing,
        pricing = pricing,
    )

def claude_agent(
    *,
    id: str = "claude",
    command: str = "claude",
    args: list[str] = [],
    model: str = "",
    use_acp_adapter: bool = False,
    permission_mode: str = "",
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    config: dict[str, str] = {},
    timeout_ms: int = 300000,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> AcpAgent:
    merged_cfg = dict(config)
    if permission_mode != "":
        merged_cfg["permission_mode"] = permission_mode
    if use_acp_adapter:
        return acp_agent(
            id = id,
            protocol = AgentProtocol.ACP,
            command = "npx",
            args = ["-y", "@agentclientprotocol/claude-agent-acp"] + args,
            model = model,
            cwd = cwd,
            env = env,
            config = merged_cfg,
            timeout_ms = timeout_ms,
            billing = billing,
            pricing = pricing,
        )
    return acp_agent(
        id = id,
        protocol = AgentProtocol.CLAUDE_CLI,
        command = command,
        args = args,
        model = model,
        cwd = cwd,
        env = env,
        config = merged_cfg,
        timeout_ms = timeout_ms,
        billing = billing,
        pricing = pricing,
    )

def codex_agent(
    *,
    id: str = "codex",
    command: str = "codex",
    args: list[str] = [],
    model: str = "",
    use_acp_adapter: bool = False,
    sandbox: str = "",
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    config: dict[str, str] = {},
    timeout_ms: int = 300000,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> AcpAgent:
    merged_cfg = dict(config)
    if sandbox != "":
        merged_cfg["sandbox"] = sandbox
    if use_acp_adapter:
        return acp_agent(
            id = id,
            protocol = AgentProtocol.ACP,
            command = "npx",
            args = ["-y", "@agentclientprotocol/codex-acp"] + args,
            model = model,
            cwd = cwd,
            env = env,
            config = merged_cfg,
            timeout_ms = timeout_ms,
            billing = billing,
            pricing = pricing,
        )
    return acp_agent(
        id = id,
        protocol = AgentProtocol.CODEX_CLI,
        command = command,
        args = args,
        model = model,
        cwd = cwd,
        env = env,
        config = merged_cfg,
        timeout_ms = timeout_ms,
        billing = billing,
        pricing = pricing,
    )

def agent_spec(
    name: str,
    *,
    id: str | None = None,
    read_only: bool = False,
    model: str = "",
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    config: dict[str, str] = {},
    timeout_ms: int = 300000,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> AcpAgent:
    norm = name.strip().lower()
    if norm in ["claude", "claude-code"]:
        return claude_agent(
            id = id if id != None else "claude",
            model = model,
            permission_mode = "plan" if read_only else "acceptEdits",
            cwd = cwd,
            env = env,
            config = config,
            timeout_ms = timeout_ms,
            billing = billing,
            pricing = pricing,
        )
    if norm == "codex":
        return codex_agent(
            id = id if id != None else "codex",
            model = model,
            sandbox = "read-only" if read_only else "",
            cwd = cwd,
            env = env,
            config = config,
            timeout_ms = timeout_ms,
            billing = billing,
            pricing = pricing,
        )
    if norm in ["agy", "antigravity"]:
        return agy_agent(
            id = id if id != None else "agy",
            args = None if read_only else ["acp", "--dangerously-skip-permissions"],
            model = model,
            sandbox = "read-only" if read_only else "",
            cwd = cwd,
            env = env,
            config = config,
            timeout_ms = timeout_ms,
            billing = billing,
            pricing = pricing,
        )
    fail("agent_spec: unknown agent `" + name + "` (expected `claude`, `codex`, or `agy`; or construct an explicit `acp_agent(...)`)")

def _normalize_agent(a):
    if type(a) == "string":
        return agent_spec(a)
    return a

def invoke_agent(
    *,
    agent: AcpAgent | str | typing.Callable[[typing.Any], AcpAgent | str],
    prompt: str | typing.Callable[[typing.Any], str],
    context: dict | typing.Callable[[typing.Any], dict] | None = None,
    tools: list[AgentTool] = [],
    id: str | None = None,
    on_done = None,
    on_error = None,
) -> Invoke:
    seen_tools = {}
    for t in tools:
        if t.name in seen_tools:
            fail("duplicate MCP tool name `" + t.name + "` in invoke_agent(...)")
        seen_tools[t.name] = True
    resolved_id = id
    if type(agent) == "string":
        resolved_agent = agent_spec(agent)
        if resolved_id == None:
            resolved_id = resolved_agent.id
    elif type(agent) == "record":
        resolved_agent = agent
        if resolved_id == None:
            resolved_id = agent.id
    else:
        resolved_agent = lambda ctx: _normalize_agent(agent(ctx))
    return invoke(
        src = "__starness_builtin_acp__",
        id = resolved_id,
        input = {
            "agent": resolved_agent,
            "prompt": prompt,
            "context": context,
            "tools": tools,
        },
        on_done = on_done,
        on_error = on_error,
    )
"#;

/// Virtual Starlark module source for `@starness/mcp` (deterministic MCP client invocations).
pub const MCP_MODULE_ID: &str = "@starness/mcp.star";
pub const MCP_MODULE_SOURCE: &str = r#"
McpTransport = enum("STDIO", "HTTP")

McpServer = record(
    id = str,
    transport = field(str, "STDIO"),
    command = field(str, ""),
    args = field(list[str], []),
    cwd = field(str | None, None),
    env = field(dict[str, str | Secret], {}),
    url = field(str, ""),
    headers = field(dict[str, str | Secret], {}),
    timeout_ms = field(int, 60000),
)

def mcp_stdio_server(
    *,
    id: str,
    command: str,
    args: list[str] = [],
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    timeout_ms: int = 60000,
) -> McpServer:
    if id == "":
        fail("mcp_stdio_server `id` must not be empty")
    if command == "":
        fail("mcp_stdio_server `command` must not be empty")
    if timeout_ms <= 0:
        fail("mcp_stdio_server `timeout_ms` must be > 0")
    return McpServer(
        id = id,
        transport = "STDIO",
        command = command,
        args = args,
        cwd = cwd,
        env = env,
        timeout_ms = timeout_ms,
    )

def mcp_http_server(
    *,
    id: str,
    url: str,
    headers: dict[str, str | Secret] = {},
    timeout_ms: int = 60000,
) -> McpServer:
    if id == "":
        fail("mcp_http_server `id` must not be empty")
    if url == "":
        fail("mcp_http_server `url` must not be empty")
    if timeout_ms <= 0:
        fail("mcp_http_server `timeout_ms` must be > 0")
    return McpServer(
        id = id,
        transport = "HTTP",
        url = url,
        headers = headers,
        timeout_ms = timeout_ms,
    )

def mcp_server(
    *,
    id: str,
    command: str = "",
    args: list[str] = [],
    cwd: str | None = None,
    env: dict[str, str | Secret] = {},
    url: str = "",
    headers: dict[str, str | Secret] = {},
    timeout_ms: int = 30000,
) -> McpServer:
    if command != "" and url != "":
        fail("mcp_server accepts either `command` (stdio) or `url` (http), not both")
    if url != "":
        return mcp_http_server(id = id, url = url, headers = headers, timeout_ms = timeout_ms)
    if command != "":
        return mcp_stdio_server(
            id = id,
            command = command,
            args = args,
            cwd = cwd,
            env = env,
            timeout_ms = timeout_ms,
        )
    fail("mcp_server requires either `command` (stdio) or `url` (http)")

McpResult = record(
    tool = str,
    is_error = bool,
    text = str,
    data = typing.Any,
)

def mcp_result(event: dict) -> McpResult:
    out = event.get("output") if "output" in event else event
    if type(out) != "dict":
        fail("mcp_result: event missing `output` dict")
    return McpResult(
        tool = str(out.get("tool", "")),
        is_error = bool(out.get("is_error", False)),
        text = str(out.get("text", "")),
        data = out.get("data", None),
    )

def invoke_mcp(
    *,
    server: McpServer | typing.Callable[[typing.Any], McpServer],
    tool: str | typing.Callable[[typing.Any], str],
    arguments: dict | typing.Callable[[typing.Any], dict] = {},
    check_tool_error: bool = True,
    id: str | None = None,
    on_done = None,
    on_error = None,
) -> Invoke:
    if type(tool) == "string" and tool == "":
        fail("invoke_mcp `tool` must not be empty")
    resolved_id = id
    if resolved_id == None and type(server) == "record" and type(tool) == "string":
        resolved_id = server.id + "_" + tool
    return invoke(
        src = "__starness_builtin_mcp__",
        id = resolved_id,
        input = {
            "server": server,
            "tool": tool,
            "arguments": arguments,
            "check_tool_error": check_tool_error,
        },
        on_done = on_done,
        on_error = on_error,
    )
"#;

/// Virtual Starlark module source for `@starness/decide` (typed LLM / System One decisions via `decision-rs`).
pub const DECIDE_MODULE_ID: &str = "@starness/decide.star";
pub const DECIDE_MODULE_SOURCE: &str = r#"
load("@starness/pricing", "BillingMode", "ModelPricing", "model_pricing", _normalize_billing = "normalize_billing")

DecisionProviderKind = enum("typesafe", "gemini", "openai", "openrouter", "cloudflare")
ImageDetail = enum("auto", "low", "high")

DecisionProvider = record(
    provider = str,
    model = str,
    api_key = field(str | Secret | None, None),
    account_id = field(str | Secret | None, None),
    endpoint = field(str | None, None),
    billing = field(str, "auto"),
    pricing = field(ModelPricing | dict | None, None),
)

DecisionQuestion = record(
    kind = str,
    instructions = str,
    yes = field(str | None, None),
    no = field(str | None, None),
    threshold = field(float, 0.5),
    options = field(list[list[str]], []),
    levels = field(list[list[str]], []),
    optional = field(bool, False),
)

DecisionImage = record(
    path = field(str | None, None),
    base64 = field(str | None, None),
    detail = field(str, "auto"),
)

def _unwrap_key(k) -> str:
    s = str(k.value) if type(k) == "enum" else str(k)
    if s == "":
        fail("decision option/level key must not be empty")
    return s

def _normalize_pairs(items, label: str, allow_bare_items: bool) -> list[list[str]]:
    out = []
    seen = {}
    if type(items) == "dict":
        for k, v in items.items():
            key_str = _unwrap_key(k)
            desc_str = _unwrap_key(v) if type(v) == "enum" else str(v)
            if desc_str == "":
                fail(label + " description for `" + key_str + "` must not be empty")
            if key_str in seen:
                fail("duplicate " + label + " key `" + key_str + "`")
            seen[key_str] = True
            out.append([key_str, desc_str])
    elif type(items) == "list" or type(items) == "tuple":
        for elem in items:
            if type(elem) == "tuple" or type(elem) == "list":
                if len(elem) != 2:
                    fail(label + " pair must have length 2 `(key, description)`")
                key_str = _unwrap_key(elem[0])
                desc_str = _unwrap_key(elem[1]) if type(elem[1]) == "enum" else str(elem[1])
            elif allow_bare_items and (type(elem) == "string" or type(elem) == "enum"):
                key_str = _unwrap_key(elem)
                desc_str = key_str
            else:
                fail(label + " list item must be a `(key, description)` pair or string/enum")
            if desc_str == "":
                fail(label + " description for `" + key_str + "` must not be empty")
            if key_str in seen:
                fail("duplicate " + label + " key `" + key_str + "`")
            seen[key_str] = True
            out.append([key_str, desc_str])
    else:
        fail(label + " must be a dict or list, got `" + type(items) + "`")
    if len(out) < 2:
        fail(label + " requires at least 2 entries")
    return out

def noul(
    instructions: str,
    *,
    yes: str | None = None,
    no: str | None = None,
    threshold: float | int = 0.5,
    optional: bool = False,
) -> DecisionQuestion:
    if instructions == "":
        fail("noul `instructions` must not be empty")
    if (yes == None) != (no == None):
        fail("noul requires both `yes` and `no` criteria when either is specified")
    if yes != None and yes == "":
        fail("noul `yes` criteria must not be empty")
    if no != None and no == "":
        fail("noul `no` criteria must not be empty")
    thresh_f = float(threshold)
    if thresh_f < 0.0 or thresh_f > 1.0:
        fail("noul `threshold` must be between 0.0 and 1.0")
    return DecisionQuestion(
        kind = "noul",
        instructions = instructions,
        yes = yes,
        no = no,
        threshold = thresh_f,
        optional = optional,
    )

def choice(
    instructions: str,
    *,
    options,
    optional: bool = False,
) -> DecisionQuestion:
    if instructions == "":
        fail("choice `instructions` must not be empty")
    pairs = _normalize_pairs(options, "choice `options`", True)
    return DecisionQuestion(
        kind = "choice",
        instructions = instructions,
        options = pairs,
        optional = optional,
    )

def score(
    instructions: str,
    *,
    levels,
    optional: bool = False,
) -> DecisionQuestion:
    if instructions == "":
        fail("score `instructions` must not be empty")
    pairs = _normalize_pairs(levels, "score `levels`", True)
    return DecisionQuestion(
        kind = "score",
        instructions = instructions,
        levels = pairs,
        optional = optional,
    )

def decision_image(
    *,
    path: str | None = None,
    base64: str | None = None,
    detail: ImageDetail | str = "auto",
) -> DecisionImage:
    if (path == None) == (base64 == None):
        fail("decision_image requires exactly one of `path` or `base64`")
    detail_str = str(detail.value) if type(detail) == "enum" else str(detail)
    if detail_str not in ["auto", "low", "high"]:
        fail("decision_image `detail` must be `auto`, `low`, or `high`")
    return DecisionImage(
        path = path,
        base64 = base64,
        detail = detail_str,
    )

def jev(
    model: str | None = None,
    *,
    api_key: str | Secret | None = None,
    endpoint: str | None = None,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> DecisionProvider:
    resolved_model = "jev-1.14.0" if model == None else model
    if resolved_model == "":
        fail("jev `model` must not be empty")
    resolved_key = api_key
    if resolved_key == None and endpoint == None:
        resolved_key = __starness_secret__("TYPESAFE_API_KEY", optional = True)
    return DecisionProvider(
        provider = "typesafe",
        model = resolved_model,
        api_key = resolved_key,
        endpoint = endpoint,
        billing = _normalize_billing(billing),
        pricing = pricing,
    )

def gemini_decision(
    model: str | None = None,
    *,
    api_key: str | Secret | None = None,
    endpoint: str | None = None,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> DecisionProvider:
    resolved_model = "gemini-decision-1" if model == None else model
    if resolved_model == "":
        fail("gemini_decision `model` must not be empty")
    resolved_key = api_key
    if resolved_key == None and endpoint == None:
        resolved_key = __starness_secret__("GEMINI_API_KEY", optional = True)
    return DecisionProvider(
        provider = "gemini",
        model = resolved_model,
        api_key = resolved_key,
        endpoint = endpoint,
        billing = _normalize_billing(billing),
        pricing = pricing,
    )

def openai_decision(
    model: str | None = None,
    *,
    api_key: str | Secret | None = None,
    endpoint: str | None = None,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> DecisionProvider:
    resolved_model = "gpt-6-luna" if model == None else model
    if resolved_model == "":
        fail("openai_decision `model` must not be empty")
    resolved_key = api_key
    if resolved_key == None and endpoint == None:
        resolved_key = __starness_secret__("OPENAI_API_KEY", optional = True)
    return DecisionProvider(
        provider = "openai",
        model = resolved_model,
        api_key = resolved_key,
        endpoint = endpoint,
        billing = _normalize_billing(billing),
        pricing = pricing,
    )

def openrouter_decision(
    model: str | None = None,
    *,
    api_key: str | Secret | None = None,
    endpoint: str | None = None,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> DecisionProvider:
    resolved_model = "typesafe/jev-1.14" if model == None else model
    if resolved_model == "":
        fail("openrouter_decision `model` must not be empty")
    resolved_key = api_key
    if resolved_key == None and endpoint == None:
        resolved_key = __starness_secret__("OPENROUTER_API_KEY", optional = True)
    return DecisionProvider(
        provider = "openrouter",
        model = resolved_model,
        api_key = resolved_key,
        endpoint = endpoint,
        billing = _normalize_billing(billing),
        pricing = pricing,
    )

def cloudflare_decision(
    model: str | None = None,
    *,
    account_id: str | Secret | None = None,
    api_key: str | Secret | None = None,
    endpoint: str | None = None,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> DecisionProvider:
    resolved_model = "clef" if model == None else model
    if resolved_model == "":
        fail("cloudflare_decision `model` must not be empty")
    resolved_acct = account_id
    resolved_key = api_key
    if endpoint == None:
        if resolved_acct == None:
            resolved_acct = __starness_secret__("CLOUDFLARE_ACCOUNT_ID", optional = True)
        if resolved_key == None:
            resolved_key = __starness_secret__("CLOUDFLARE_API_TOKEN", optional = True)
    return DecisionProvider(
        provider = "cloudflare",
        model = resolved_model,
        api_key = resolved_key,
        account_id = resolved_acct,
        endpoint = endpoint,
        billing = _normalize_billing(billing),
        pricing = pricing,
    )

def decision_model(
    model: str,
    *,
    api_key = None,
    endpoint: str | None = None,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> DecisionProvider:
    lower = model.strip().lower()
    if lower == "":
        fail("decision_model `model` must not be empty")
    if lower.startswith("gemini"):
        return gemini_decision(
            model = model,
            api_key = api_key,
            endpoint = endpoint,
            billing = billing,
            pricing = pricing,
        )
    if "/" in lower:
        return openrouter_decision(
            model = model,
            api_key = api_key,
            endpoint = endpoint,
            billing = billing,
            pricing = pricing,
        )
    return openai_decision(
        model = model,
        api_key = api_key,
        endpoint = endpoint,
        billing = billing,
        pricing = pricing,
    )

def _normalize_decision_provider(p):
    if type(p) == "string":
        return decision_model(p)
    return p

def invoke_decision(
    *,
    provider: DecisionProvider | str | typing.Callable[[typing.Any], DecisionProvider | str],
    evidence: dict | str | typing.Callable[[typing.Any], typing.Any],
    questions: dict[str, DecisionQuestion],
    images = None,
    timeout_ms: int = 15000,
    id: str | None = None,
    on_done = None,
    on_error = None,
) -> Invoke:
    if len(questions) == 0:
        fail("invoke_decision `questions` must contain at least one question")
    if timeout_ms <= 0 or timeout_ms > 120000:
        fail("invoke_decision `timeout_ms` must be in 1..=120000")
    resolved_id = id
    if type(provider) == "string":
        resolved_provider = decision_model(provider)
        if resolved_id == None:
            resolved_id = resolved_provider.provider + "_decision"
    elif type(provider) == "record":
        resolved_provider = provider
        if resolved_id == None:
            resolved_id = provider.provider + "_decision"
    else:
        resolved_provider = lambda ctx: _normalize_decision_provider(provider(ctx))
    return invoke(
        src = "__starness_builtin_decide__",
        id = resolved_id,
        input = {
            "provider": resolved_provider,
            "evidence": evidence,
            "questions": questions,
            "images": images,
            "timeout_ms": timeout_ms,
        },
        on_done = on_done,
        on_error = on_error,
    )

def answer(event: dict, name: str) -> dict:
    out = event.get("output") if "output" in event else event
    if type(out) != "dict":
        fail("decision `answer`: event missing `output` dict")
    answers = out.get("answers") if "answers" in out else out
    if type(answers) != "dict" or name not in answers:
        fail("decision answer `" + name + "` not found in event")
    ans = answers[name]
    if type(ans) != "dict":
        fail("decision answer `" + name + "` is not a dict")
    return ans

def refused(event: dict, name: str) -> bool:
    return bool(answer(event, name).get("refused", False))

def prob(event: dict, name: str) -> float:
    ans = answer(event, name)
    if bool(ans.get("refused", False)):
        return 0.0
    p = ans.get("probability")
    return float(p) if p != None else 0.0

def is_yes(event: dict, name: str, threshold: float | int | None = None) -> bool:
    ans = answer(event, name)
    if bool(ans.get("refused", False)):
        return False
    p = ans.get("probability")
    if p == None:
        return False
    gate = float(threshold) if threshold != None else float(ans.get("threshold", 0.5))
    return float(p) >= gate

def selected(event: dict, name: str) -> str | None:
    ans = answer(event, name)
    if bool(ans.get("refused", False)):
        return None
    val = ans.get("selected")
    return str(val) if val != None else None

def level(event: dict, name: str) -> str | None:
    ans = answer(event, name)
    if bool(ans.get("refused", False)):
        return None
    val = ans.get("level")
    return str(val) if val != None else None

def score_value(event: dict, name: str) -> float | None:
    ans = answer(event, name)
    if bool(ans.get("refused", False)):
        return None
    val = ans.get("score")
    return float(val) if val != None else None

def confidence(event: dict, name: str) -> float | None:
    ans = answer(event, name)
    if bool(ans.get("refused", False)):
        return None
    val = ans.get("confidence")
    return float(val) if val != None else None
"#;

/// Virtual Starlark module source for `@starness/llm` (chat, tool calling, structured `Record` extraction, attachments, and caching via `genai`).
pub const LLM_MODULE_ID: &str = "@starness/llm.star";
pub const LLM_MODULE_SOURCE: &str = r#"
load("@starness/pricing", "BillingMode", "ModelPricing", "model_pricing", _normalize_billing = "normalize_billing")

ReasoningEffort = enum("zero", "minimal", "low", "medium", "high", "xhigh", "max")
CachePolicy = enum("ephemeral", "memory", "5m", "1h", "24h")
ToolChoice = enum("auto", "none", "required")

llm_structured = __starness_llm_structured__

LlmModel = record(
    model = str,
    api_key = field(str | Secret | None, None),
    endpoint = field(str | None, None),
    temperature = field(float | None, None),
    max_tokens = field(int | None, None),
    top_p = field(float | None, None),
    reasoning_effort = field(str | None, None),
    billing = field(str, "auto"),
    pricing = field(ModelPricing | dict | None, None),
)

LlmAttachment = record(
    path = field(str | None, None),
    base64 = field(str | None, None),
    url = field(str | None, None),
    blob_id = field(str | None, None),
    mime = field(str | None, None),
    name = field(str | None, None),
)

LlmMessage = record(
    role = field(str, "assistant"),
    text = field(str, ""),
    attachments = field(list[LlmAttachment], []),
    call_id = field(str | None, None),
    fn_name = field(str | None, None),
    content = field(typing.Any, None),
    results = field(list | None, None),
    is_error = field(bool, False),
    cache = field(str | None, None),
    raw = field(dict | None, None),
)

def _normalize_cache(cache: CachePolicy | str | None) -> str | None:
    if cache == None:
        return None
    raw = str(cache.value) if type(cache) == "enum" else str(cache).lower()
    if raw not in ["ephemeral", "memory", "5m", "1h", "24h"]:
        fail("`cache` must be one of `ephemeral`, `memory`, `5m`, `1h`, or `24h`, got `" + raw + "`")
    return raw

def llm_model(
    model: str,
    *,
    api_key: str | Secret | None = None,
    endpoint: str | None = None,
    temperature: float | int | None = None,
    max_tokens: int | None = None,
    top_p: float | int | None = None,
    reasoning_effort: ReasoningEffort | str | None = None,
    billing: BillingMode | str = "auto",
    pricing: ModelPricing | dict | None = None,
) -> LlmModel:
    if model == "":
        fail("llm_model `model` must not be empty")
    temp_f = float(temperature) if temperature != None else None
    if temp_f != None and temp_f < 0.0:
        fail("llm_model `temperature` must be >= 0.0")
    if max_tokens != None and max_tokens <= 0:
        fail("llm_model `max_tokens` must be > 0")
    top_p_f = float(top_p) if top_p != None else None
    if top_p_f != None and (top_p_f <= 0.0 or top_p_f > 1.0):
        fail("llm_model `top_p` must be in (0.0, 1.0]")
    effort_str = None
    if reasoning_effort != None:
        raw_effort = str(reasoning_effort.value) if type(reasoning_effort) == "enum" else str(reasoning_effort).lower()
        if raw_effort == "none":
            raw_effort = "zero"
        if raw_effort not in ["zero", "minimal", "low", "medium", "high", "xhigh", "max"]:
            fail("llm_model `reasoning_effort` must be one of `zero`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`")
        effort_str = raw_effort
    return LlmModel(
        model = model,
        api_key = api_key,
        endpoint = endpoint,
        temperature = temp_f,
        max_tokens = max_tokens,
        top_p = top_p_f,
        reasoning_effort = effort_str,
        billing = _normalize_billing(billing),
        pricing = pricing,
    )

def attachment(
    *,
    path: str | None = None,
    base64: str | None = None,
    url: str | None = None,
    blob_id: str | None = None,
    mime: str | None = None,
    name: str | None = None,
) -> LlmAttachment:
    sources = (
        (1 if path != None else 0)
        + (1 if base64 != None else 0)
        + (1 if url != None else 0)
        + (1 if blob_id != None else 0)
    )
    if sources != 1:
        fail("attachment requires exactly one of `path`, `base64`, `url`, or `blob_id`")
    if path != None and path == "":
        fail("attachment `path` must not be empty")
    if blob_id != None and blob_id == "":
        fail("attachment `blob_id` must not be empty")
    if base64 != None:
        if base64 == "":
            fail("attachment `base64` must not be empty")
        if mime == None or mime == "":
            fail("attachment with `base64` requires `mime` (e.g. `image/png`)")
    if url != None:
        if url == "":
            fail("attachment `url` must not be empty")
        if mime == None or mime == "":
            fail("attachment with `url` requires `mime` (e.g. `image/png`)")
    return LlmAttachment(
        path = path,
        base64 = base64,
        url = url,
        blob_id = blob_id,
        mime = mime,
        name = name,
    )

def attachments_from(items: list) -> list[LlmAttachment]:
    out: list[LlmAttachment] = []
    for item in items:
        if type(item) == "record":
            out.append(item)
        elif type(item) == "dict":
            path = item.get("path")
            b64 = item.get("base64")
            url = item.get("url")
            blob_id = item.get("blob_id")
            mime = item.get("mime")
            name = item.get("name")
            mime_str = str(mime) if mime != None and str(mime) != "" else None
            name_str = str(name) if name != None and str(name) != "" else None
            if path != None and str(path) != "":
                out.append(attachment(path = str(path), mime = mime_str, name = name_str))
            elif blob_id != None and str(blob_id) != "":
                out.append(attachment(blob_id = str(blob_id), mime = mime_str, name = name_str))
            elif b64 != None and str(b64) != "":
                out.append(attachment(base64 = str(b64), mime = mime_str, name = name_str))
            elif url != None and str(url) != "":
                out.append(attachment(url = str(url), mime = mime_str, name = name_str))
    return out

def system_msg(
    text: str,
    *,
    cache: CachePolicy | str | None = None,
) -> LlmMessage:
    if text == "":
        fail("system_msg `text` must not be empty")
    return LlmMessage(
        role = "system",
        text = text,
        cache = _normalize_cache(cache),
    )

def user_msg(
    text: str = "",
    *,
    attachments: list[LlmAttachment] = [],
    cache: CachePolicy | str | None = None,
) -> LlmMessage:
    if text == "" and len(attachments) == 0:
        fail("user_msg requires non-empty `text` or at least one `attachment(...)`")
    return LlmMessage(
        role = "user",
        text = text,
        attachments = attachments,
        cache = _normalize_cache(cache),
    )

def _text_from_parts(parts: list) -> str:
    chunks = []
    for part in parts:
        if type(part) == "dict" and "text" in part and type(part["text"]) == "dict":
            t = part["text"].get("text")
            if type(t) == "string":
                chunks.append(t)
    return "".join(chunks)

def assistant_msg(
    event_or_text,
    *,
    cache: CachePolicy | str | None = None,
) -> LlmMessage:
    cache_str = _normalize_cache(cache)
    if type(event_or_text) == "string":
        return LlmMessage(
            role = "assistant",
            text = event_or_text,
            cache = cache_str,
        )
    if type(event_or_text) == "dict":
        out = event_or_text.get("output") if "output" in event_or_text else event_or_text
        if type(out) == "dict":
            if "parts" in out and type(out["parts"]) == "list":
                return LlmMessage(
                    role = str(out.get("role", "assistant")),
                    text = _text_from_parts(out["parts"]),
                    cache = cache_str if cache_str != None else out.get("cache"),
                    raw = out,
                )
            if "message" in out and type(out["message"]) == "dict":
                inner_msg = out["message"]
                raw_inner = inner_msg if "parts" in inner_msg and type(inner_msg["parts"]) == "list" else None
                return LlmMessage(
                    role = "assistant",
                    text = str(out.get("text", "")),
                    cache = cache_str if cache_str != None else inner_msg.get("cache"),
                    raw = raw_inner,
                )
            if "text" in out:
                return LlmMessage(
                    role = "assistant",
                    text = str(out["text"]),
                    cache = cache_str,
                )
    fail("assistant_msg expects a string or an @starness/llm `on_done` event dict")

ToolCall = record(
    id = str,
    name = str,
    args = dict,
)

def tool_result(
    call_or_id,
    content,
    *,
    fn_name: str | None = None,
    is_error: bool = False,
    cache: CachePolicy | str | None = None,
) -> LlmMessage:
    call_id = ""
    resolved_fn = fn_name
    if type(call_or_id) == "record":
        call_id = str(call_or_id.id)
        if resolved_fn == None:
            resolved_fn = str(call_or_id.name)
    elif type(call_or_id) == "dict":
        raw_id = call_or_id.get("id")
        call_id = str(raw_id) if raw_id != None else ""
        if resolved_fn == None:
            raw_name = call_or_id.get("name")
            resolved_fn = str(raw_name) if raw_name != None else None
    else:
        call_id = str(call_or_id) if call_or_id != None else ""
    if call_id == "":
        fail("tool_result requires a non-empty tool call `id` or tool-call dict")
    return LlmMessage(
        role = "tool",
        call_id = call_id,
        fn_name = resolved_fn,
        content = content,
        is_error = bool(is_error),
        cache = _normalize_cache(cache),
    )

def tool_results_msg(
    results: list[LlmMessage],
    *,
    cache: CachePolicy | str | None = None,
) -> LlmMessage:
    if len(results) == 0:
        fail("tool_results_msg requires at least one tool_result(...)")
    for item in results:
        is_valid_rec = type(item) == "record" and item.role == "tool" and bool(item.call_id)
        is_valid_dict = type(item) == "dict" and item.get("role") == "tool" and bool(item.get("call_id"))
        if not is_valid_rec and not is_valid_dict:
            fail("tool_results_msg items must be created with tool_result(...)")
    return LlmMessage(
        role = "tool",
        results = results,
        cache = _normalize_cache(cache),
    )

def tool_def(
    name: str,
    *,
    description: str = "",
    schema = None,
    strict: bool | None = None,
    cache: CachePolicy | str | None = None,
) -> dict:
    if name == "":
        fail("tool_def `name` must not be empty")
    compiled_schema = __starness_derive_llm_schema__(schema)
    return {
        "name": name,
        "description": description,
        "schema": compiled_schema,
        "strict": strict,
        "cache": _normalize_cache(cache),
    }

def invoke_llm(
    *,
    model: LlmModel | str | typing.Callable[[typing.Any], LlmModel | str],
    prompt: str | typing.Callable[[typing.Any], str] | None = None,
    messages: list | typing.Callable[[typing.Any], list] | None = None,
    system: str | typing.Callable[[typing.Any], str] | None = None,
    system_cache: CachePolicy | str | None = None,
    context = None,
    tools: list = [],
    tool_choice: ToolChoice | str | None = None,
    schema = None,
    stream: bool = True,
    timeout_ms: int = 60000,
    id: str | None = None,
    on_done = None,
    on_error = None,
) -> Invoke:
    if prompt == None and messages == None:
        fail("invoke_llm requires `prompt` or `messages`")
    if type(prompt) == "string" and prompt == "" and messages == None:
        fail("invoke_llm `prompt` must not be empty")
    if timeout_ms <= 0:
        fail("invoke_llm `timeout_ms` must be > 0")
    model_or_fn = llm_model(model) if type(model) == "string" else model
    compiled_schema = __starness_derive_llm_schema__(schema)
    choice_str = None
    if tool_choice != None:
        choice_str = str(tool_choice.value) if type(tool_choice) == "enum" else str(tool_choice)
        if choice_str == "":
            fail("invoke_llm `tool_choice` must not be empty")
    return invoke(
        src = "__starness_builtin_llm__",
        id = id,
        input = {
            "model": model_or_fn,
            "prompt": prompt,
            "messages": messages,
            "system": system,
            "system_cache": _normalize_cache(system_cache),
            "context": context,
            "tools": tools,
            "tool_choice": choice_str,
            "schema": compiled_schema,
            "stream": stream,
            "timeout_ms": timeout_ms,
        },
        on_done = on_done,
        on_error = on_error,
    )

def llm_text(event: dict) -> str:
    out = event.get("output") if "output" in event else event
    if type(out) != "dict":
        fail("llm_text: event missing `output` dict")
    txt = out.get("text")
    return str(txt) if txt != None else ""

def llm_tool_calls(event: dict) -> list[ToolCall]:
    out = event.get("output") if "output" in event else event
    if type(out) != "dict":
        fail("llm_tool_calls: event missing `output` dict")
    raw_calls = out.get("tool_calls")
    if raw_calls == None:
        return []
    typed = []
    for c in raw_calls:
        if type(c) == "record":
            typed.append(c)
        elif type(c) == "dict":
            raw_args = c.get("args", {})
            typed.append(ToolCall(
                id = str(c.get("id", "")),
                name = str(c.get("name", "")),
                args = raw_args if type(raw_args) == "dict" else {},
            ))
    return typed

def has_tool_calls(event: dict) -> bool:
    return len(llm_tool_calls(event)) > 0

def llm_tool_call(event: dict) -> ToolCall | None:
    calls = llm_tool_calls(event)
    return calls[0] if len(calls) > 0 else None
"#;

/// Virtual Starlark module source for `@starness/test`.
pub const TEST_MODULE_ID: &str = "@starness/test.star";
pub const TEST_MODULE_SOURCE: &str = r#"
# ---------------------------------------------------------------------------
# 1. Suite & Scenario Containers
# ---------------------------------------------------------------------------

def suite(
    machine: StateChart,
    stubs: list[dict] = [],
    scenarios: list[dict] = [],
):
    return __starness_test_suite__(
        machine = machine,
        stubs = stubs,
        scenarios = scenarios,
    )

def scenario(
    name: str,
    context = {},
    stubs: list[dict] = [],
    steps: list[dict] = [],
    expect: list[dict] = [],
    max_transitions: int = 256,
) -> dict:
    return {
        "name": name,
        "context": context,
        "stubs": stubs,
        "steps": steps,
        "expect": expect,
        "max_transitions": max_transitions,
    }

def stub_sequence(
    target: StateId | str,
    items: list[dict],
    repeat_last: bool = False,
) -> dict:
    return {
        "__kind": "sequence",
        "target": target,
        "items": items,
        "repeat_last": repeat_last,
    }

# ---------------------------------------------------------------------------
# 2. Domain Stubs (Pure Canned Inputs — Zero Matchers)
# ---------------------------------------------------------------------------

def decision_answer(
    answer = None,
    prob: float = 1.0,
    rationale: str = "",
    refused: bool = False,
    confidence: float | None = None,
) -> dict:
    return {
        "__decision_answer": True,
        "answer": answer,
        "prob": prob,
        "rationale": rationale,
        "refused": refused,
        "confidence": confidence,
    }

def stub_decision(
    target: StateId | str | None = None,
    answers: dict = {},
    respond = None,
    error = None,
) -> dict:
    return {
        "__kind": "decide",
        "target": target,
        "answers": answers,
        "respond": respond,
        "error": error,
    }

def stub_llm(
    target: StateId | str | None = None,
    text: str = "",
    output = None,
    tool_calls: list[dict] = [],
    usage: dict = {"input_tokens": 0, "output_tokens": 0},
    respond = None,
    error = None,
) -> dict:
    return {
        "__kind": "llm",
        "target": target,
        "text": text,
        "output": output,
        "tool_calls": tool_calls,
        "usage": usage,
        "respond": respond,
        "error": error,
    }

def stub_agent(
    target: StateId | str | None = None,
    text: str = "",
    artifacts: dict = {},
    usage: dict | None = None,
    respond = None,
    error = None,
) -> dict:
    return {
        "__kind": "acp",
        "target": target,
        "text": text,
        "artifacts": artifacts,
        "usage": usage,
        "respond": respond,
        "error": error,
    }

def stub_cmd(
    target: StateId | str | None = None,
    exit_code: int = 0,
    stdout: str = "",
    stderr: str = "",
    respond = None,
    error = None,
) -> dict:
    return {
        "__kind": "exec",
        "target": target,
        "exit_code": exit_code,
        "stdout": stdout,
        "stderr": stderr,
        "respond": respond,
        "error": error,
    }

def stub_mcp(
    target: StateId | str | None = None,
    tool: str | None = None,
    result = {},
    is_error: bool = False,
    respond = None,
    error = None,
) -> dict:
    return {
        "__kind": "mcp",
        "target": target,
        "tool": tool,
        "result": result,
        "is_error": is_error,
        "respond": respond,
        "error": error,
    }

def stub_http(
    target: StateId | str | None = None,
    status: int = 200,
    json = None,
    body: str = "",
    headers: dict[str, str] = {},
    respond = None,
    error = None,
) -> dict:
    return {
        "__kind": "http",
        "target": target,
        "status": status,
        "json": json,
        "body": body,
        "headers": headers,
        "respond": respond,
        "error": error,
    }

def stub_statechart(
    target: StateId | str | None = None,
    final_state: str = "done",
    output = None,
    context = None,
    usage = None,
    real_statechart: bool = False,
    stubs: list[dict] = [],
    respond = None,
    error = None,
) -> dict:
    return {
        "__kind": "statechart",
        "target": target,
        "final_state": final_state,
        "output": output,
        "context": context,
        "usage": usage,
        "real_statechart": real_statechart,
        "stubs": stubs,
        "respond": respond,
        "error": error,
    }

# ---------------------------------------------------------------------------
# 3. Interactive Steps (Wait States & Virtual Clock)
# ---------------------------------------------------------------------------

def send_event(
    event,
    payload = {},
) -> dict:
    return {
        "__step": "send_event",
        "event": event,
        "payload": payload,
    }

def advance_time(duration: str | int) -> dict:
    return {
        "__step": "advance_time",
        "duration": duration,
    }

def assert_state(state: StateId | list[StateId]) -> dict:
    return {
        "__step": "assert_state",
        "state": state,
    }

# ---------------------------------------------------------------------------
# 4. Post-Run Expectations & Recorded Invocation Inspection
# ---------------------------------------------------------------------------

def assert_terminal(state: StateId) -> dict:
    return {
        "__expect": "terminal",
        "state": state,
    }

def assert_quiescent(state: StateId) -> dict:
    return {
        "__expect": "quiescent",
        "state": state,
    }

def assert_visited(
    states: list[StateId],
    exact: bool = False,
) -> dict:
    return {
        "__expect": "visited",
        "states": states,
        "exact": exact,
    }

def assert_not_visited(states: list[StateId]) -> dict:
    return {
        "__expect": "not_visited",
        "states": states,
    }

def assert_context(**expected_fields) -> dict:
    return {
        "__expect": "context",
        "fields": expected_fields,
    }

def assert_context_where(pred, label: str = "") -> dict:
    return {
        "__expect": "context_where",
        "pred": pred,
        "label": label,
    }

def assert_output(expected) -> dict:
    return {
        "__expect": "output",
        "expected": expected,
    }

def assert_invoked(
    target: StateId | str,
    tool: str | None = None,
    times: int | None = None,
    check = None,
    label: str = "",
) -> dict:
    return {
        "__expect": "invoked",
        "target": target,
        "tool": tool,
        "times": times,
        "check": check,
        "label": label,
    }
"#;

/// Declarative specification for a built-in `@starness/*` virtual module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinModuleSpec {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub source: &'static str,
}

/// Single authoritative registry of built-in `@starness/*` virtual modules shared by compiler and LSP.
pub const BUILTIN_MODULES: &[BuiltinModuleSpec] = &[
    BuiltinModuleSpec {
        id: PRICING_MODULE_ID,
        aliases: &["@starness/pricing"],
        source: PRICING_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: HTTP_MODULE_ID,
        aliases: &["@starness/http"],
        source: HTTP_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: EXEC_MODULE_ID,
        aliases: &["@starness/exec"],
        source: EXEC_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: ACP_MODULE_ID,
        aliases: &["@starness/acp", "@starness/agents"],
        source: ACP_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: MCP_MODULE_ID,
        aliases: &["@starness/mcp"],
        source: MCP_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: SECRETS_MODULE_ID,
        aliases: &["@starness/secrets"],
        source: SECRETS_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: DECIDE_MODULE_ID,
        aliases: &["@starness/decide"],
        source: DECIDE_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: LLM_MODULE_ID,
        aliases: &["@starness/llm"],
        source: LLM_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: STATECHART_MODULE_ID,
        aliases: &["@starness/statechart"],
        source: STATECHART_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: CLOCK_MODULE_ID,
        aliases: &["@starness/clock"],
        source: CLOCK_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: TEST_MODULE_ID,
        aliases: &["@starness/test"],
        source: TEST_MODULE_SOURCE,
    },
    BuiltinModuleSpec {
        id: EVAL_MODULE_ID,
        aliases: &["@starness/eval"],
        source: EVAL_MODULE_SOURCE,
    },
];

/// Resolves a `@starness/*` virtual module path to `(canonical_module_id, source_code)`.
pub fn resolve_builtin_module(load_path: &str) -> Option<(&'static str, &'static str)> {
    let trimmed = load_path.strip_prefix('/').unwrap_or(load_path);
    let stem = trimmed.strip_suffix(".star").unwrap_or(trimmed);
    BUILTIN_MODULES
        .iter()
        .find(|spec| spec.aliases.contains(&stem))
        .map(|spec| (spec.id, spec.source))
}

/// Virtual Starlark module source for `@starness/eval`.
pub const EVAL_MODULE_ID: &str = "@starness/eval.star";
pub const EVAL_MODULE_SOURCE: &str = r#"
# ---------------------------------------------------------------------------
# 1. Eval Suite & Cases
# ---------------------------------------------------------------------------

def eval_suite(
    machine: StateChart,
    dataset = [],
    trials: int = 1,
    concurrency: int = 4,
    max_cost_usd = None,
    trial_max_cost_usd = None,
    max_transitions: int = 256,
    graders: list[dict] = [],
    name: str | None = None,
):
    return __starness_eval_suite__(
        machine = machine,
        dataset = dataset,
        trials = trials,
        concurrency = concurrency,
        max_cost_usd = max_cost_usd,
        trial_max_cost_usd = trial_max_cost_usd,
        max_transitions = max_transitions,
        graders = graders,
        name = name,
    )

def eval_case(
    name: str,
    context = {},
    events: list[dict] = [],
    expected = {},
    tags: list[str] = [],
) -> dict:
    return {
        "name": name,
        "context": context,
        "events": events,
        "expected": expected,
        "tags": tags,
    }

def send_event(event, payload = None) -> dict:
    ev_name = event if type(event) == "string" else str(event)
    return {
        "event": ev_name,
        "payload": payload,
    }

# ---------------------------------------------------------------------------
# 2. Dataset Loaders
# ---------------------------------------------------------------------------

def jsonl_dataset(
    path: str,
    instruction_key: str | None = None,
) -> dict:
    return {
        "__kind": "jsonl_dataset",
        "path": path,
        "instruction_key": instruction_key,
    }

def harbor_dataset(
    path: str,
    context_key: str = "instruction",
    event = None,
    event_field: str = "text",
) -> dict:
    ev_name = None if event == None else (event if type(event) == "string" else str(event))
    return {
        "__kind": "harbor_dataset",
        "path": path,
        "context_key": context_key,
        "event": ev_name,
        "event_field": event_field,
    }

# ---------------------------------------------------------------------------
# 3. Graders
# ---------------------------------------------------------------------------

def grade_result(score, feedback: str = "") -> dict:
    return {
        "score": score,
        "feedback": feedback,
    }

def grade_fn(
    name: str,
    fn,
    weight = 1.0,
) -> dict:
    return {
        "__kind": "grade_fn",
        "name": name,
        "fn": fn,
        "weight": weight,
    }

def grade_final_state(
    name: str = "final_state",
    target = None,
    weight = 1.0,
) -> dict:
    return {
        "__kind": "grade_final_state",
        "name": name,
        "target": target,
        "weight": weight,
    }

def grade_decide(
    name: str,
    question: str,
    provider = None,
    evidence = None,
    threshold = 0.5,
    weight = 1.0,
) -> dict:
    return {
        "__kind": "grade_decide",
        "name": name,
        "question": question,
        "provider": provider,
        "evidence": evidence,
        "threshold": threshold,
        "weight": weight,
    }

def grade_llm(
    name: str,
    prompt,
    model: str = "claude-haiku-5-5",
    system: str | None = None,
    weight = 1.0,
) -> dict:
    return {
        "__kind": "grade_llm",
        "name": name,
        "prompt": prompt,
        "model": model,
        "system": system,
        "weight": weight,
    }
"#;

/// Returns `true` if `service_name` is one of the built-in `@starness/*` runtime services.
pub fn is_builtin_service(service_name: &str) -> bool {
    BuiltinService::from_service_name(service_name).is_some()
}
