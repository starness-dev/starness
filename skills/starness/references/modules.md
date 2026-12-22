# `@starness/*` Standard Modules Guide

When, why, and how to use every built-in `@starness/*` module.

---

## 1. `@starness/decide` — Calibrated Decision Models

**When & Why:** Use for fast, cheap, high-volume routing gates where you need **calibrated probabilities** and explicit **refusal handling** (yes/no `noul`, multi-class `choice`, ordered `score`). Unlike free-form LLM prompts, `@starness/decide` lets you branch deterministically on `prob(ev, name) >= 0.85` and fall back to a human whenever `refused(ev, name)` is `True` or confidence is low.

**Providers:** `jev()` (default), `gemini_decision()`, `openai_decision()`, `openrouter_decision()`, `cloudflare_decision()`. All accept `model = ...` (omit or pass `None` for the provider default, e.g. `"gpt-6-luna"` for `openai_decision()`), `api_key = secret(...)`, and `endpoint = ...`. Run `starness models list --type decision` to browse supported hosted decision models; `starness check` and the runtime reject known chat-only models (e.g. `gpt-5.4-mini`) unless a custom `endpoint` is provided.

**Pattern:**
```python
load(
    "@starness/decide",
    "choice", "confidence", "invoke_decision", "is_yes", "jev",
    "level", "noul", "prob", "refused", "score", "score_value", "selected",
)

Team = enum("BILLING", "TECHNICAL", "SECURITY")

invoke_decision(
    provider = jev(),
    evidence = lambda ctx: {"subject": ctx.subject, "body": ctx.body},
    questions = {
        "refund": noul("Is the customer asking for a refund?", yes = "Explicitly requests refund.", no = "No refund requested.", threshold = 0.85),
        "team": choice("Which team owns this ticket?", options = {
            Team.BILLING: "Invoices and refunds.",
            Team.TECHNICAL: "Bugs and outages.",
            Team.SECURITY: "Account takeover or vulnerabilities.",
        }, optional = True),
        "urgency": score("How urgent is this?", levels = ["routine", "today", "urgent", "critical"]),
    },
    on_done = [
        outcome(
            target = S.auto_refund,
            guard = lambda _c, ev: not refused(ev, "team") and selected(ev, "team") == Team.BILLING.value and is_yes(ev, "refund") and prob(ev, "team") >= 0.85,
            assign = save_triage,
        ),
        outcome(target = S.awaiting_human, assign = save_triage),
    ],
    on_error = S.failed,
)
```

---

## 2. `@starness/llm` — LLMs, Structured `Record`s & Custom Tool Loops

**When & Why:** Use for:
1. **Single-shot text or structured `Record` extraction** (`prompt = ...`, `schema = MyRecord`) — Starness compiles your Starlark `record(...)` (including nested `record`s and `enum`s) into a constrained-decoding JSON Schema and rehydrates the reply back into a typed Starlark `Record` via `llm_structured(ev, MyRecord)`.
2. **Custom multi-turn chat & tool-calling harnesses** (`messages = lambda ctx: ctx.messages`, `tools = [tool_def(...)]`) — ideal when you want full statechart control over the tool loop, human interrupts, prompt caching (`CachePolicy`), and multimodal `attachment(...)` inputs.

**Model naming:** Pass a model string (`"gpt-6-luna"`, `"gemini-2.5-flash"`, `"claude-sonnet-4-5"`) or `llm_model(model, *, api_key = None, endpoint = None, temperature = None, max_tokens = None, top_p = None, reasoning_effort = None)`. Run `starness models list` (with `--provider`, `--capability structured_output,tool_call,reasoning,vision`, `--search`) to discover current models from the local `models.dev` catalog. Provider env vars (`OPENAI_API_KEY`, `GEMINI_API_KEY`, `ANTHROPIC_API_KEY`, etc.) are automatically resolved and scrubbed when `api_key` is omitted.

**Pattern A — Single-shot typed `Record` extraction:**
```python
load("@starness/llm", "invoke_llm", "llm_structured", "llm_text")

Summary = record(headline = str, breaking = bool, tags = list[str])

invoke_llm(
    model = "gpt-6-luna",
    system = "Summarize the release.",
    prompt = lambda ctx: ctx.commits,
    context = lambda ctx: {"version": ctx.version},  # optional <context>...</context> block
    schema = Summary,
    stream = True,
    on_done = outcome(
        target = S.next,
        assign = lambda ctx, ev: update(ctx, headline = llm_structured(ev, Summary).headline),
    ),
    on_error = S.failed,
)
```

**Pattern B — Multi-turn tool loop (typed `LlmMessage` + lossless round-tripping + attachments):**
```python
load(
    "@starness/llm",
    "CachePolicy", "LlmAttachment", "LlmMessage", "ToolCall", "ToolChoice",
    "assistant_msg", "attachment", "attachments_from", "has_tool_calls",
    "invoke_llm", "llm_tool_call", "llm_tool_calls", "system_msg",
    "tool_def", "tool_result", "tool_results_msg", "user_msg",
)

BashArgs = record(command = str)
ChatCtx = record(
    messages = field(list[LlmMessage], []),
    pending_call = field(ToolCall | None, None),
    error = field(str, ""),
)

# 1. Append user message (with optional file attachments from PromptInput `allow_attachments: true`):
#    ctx.messages + [user_msg(str(ev.get("text", "")).strip(), attachments = attachments_from(ev.get("files", [])))]
#    Or construct directly: attachment(path = "ui.png") -> LlmAttachment
# 2. Invoke LLM with tools + system prompt caching:
invoke_llm(
    model = "gpt-6-luna",
    system = "You are a coding assistant.",
    system_cache = CachePolicy.ephemeral,  # "ephemeral" | "memory" | "5m" | "1h" | "24h"
    messages = lambda ctx: ctx.messages,
    tools = [tool_def("bash", description = "Run a shell command", schema = BashArgs)],
    tool_choice = ToolChoice.auto,         # "auto" | "none" | "required" | "<tool_name>"
    on_done = [
        outcome(
            target = S.acting,
            guard = lambda _c, ev: has_tool_calls(ev),
            assign = lambda ctx, ev: update(
                ctx,
                messages = ctx.messages + [assistant_msg(ev)],  # preserves tool calls + reasoning + thought signatures!
                pending_call = llm_tool_call(ev),
            ),
        ),
        outcome(
            target = S.gather_input,
            assign = lambda ctx, ev: update(ctx, messages = ctx.messages + [assistant_msg(ev)]),
        ),
    ],
    on_error = outcome(
        target = S.failed,
        assign = lambda ctx, ev: update(ctx, error = str(ev.get("error", "LLM request failed"))),
    ),
)
# 3. After executing the tool in S.acting, append `tool_result(ctx.pending_call, ev["output"], is_error=...)`
#    (passing the ToolCall preserves BOTH `call_id` and `fn_name` for OpenAI, Anthropic, and Gemini;
#     `is_error = True` records a typed tool failure on `LlmMessage`).
#    For parallel tool calls, batch them with `tool_results_msg([tool_result(c, out, is_error=...), ...])`.
```

---

## 3. `@starness/acp` — Orchestrating Existing Coding Harnesses

**When & Why:** Use when a state needs deep, multi-step repository exploration, file editing, or autonomous debugging — delegating to **Claude Code** (`claude_agent`), **Codex** (`codex_agent`), **Antigravity** (`agy_agent`), or any ACP v1 agent (`acp_agent`, supporting `permission_mode = "auto_approve" | "read_only" | "deny_all"`).

**Typed Handoffs via Turn-Scoped MCP Tools:** Give the agent `read_tool(...)`s (pure Starlark queries over `ctx`) and `artifact_tool(...)`s (validated against a Starlark `record(...)` schema with optional `validate = fn`). If `required = True`, the turn cannot succeed until the agent submits a valid artifact, which you extract cleanly with `artifact(ev, "tool_name", RecordType)` or `artifact_list(ev, "tool_name", RecordType)`.

```python
load(
    "@starness/acp",
    "ArtifactMode", "acp_agent", "agy_agent", "artifact", "artifact_list",
    "artifact_tool", "claude_agent", "codex_agent", "invoke_agent", "read_tool",
)

Plan = record(summary = str, files = list[str])

invoke_agent(
    agent = agy_agent(id = "planner", model = "", cwd = None, timeout_ms = 300000),
    prompt = lambda ctx: "Plan the fix for: " + ctx.task,
    context = lambda ctx: {"errors": ctx.test_errors},
    tools = [
        read_tool("get_errors", description = "Inspect failing test output", handler = lambda ctx, _args: ctx.test_errors),
        artifact_tool("submit_plan", description = "Submit plan", schema = Plan, mode = ArtifactMode.replace, required = True),
    ],
    on_done = outcome(
        target = S.coding,
        assign = lambda ctx, ev: update(ctx, plan = artifact(ev, "submit_plan", Plan).summary),
    ),
    on_error = S.failed,
)
```

**AI gateway routing, subscription auth, and BYOK precedence.** When `STARNESS_AI_GATEWAY_URL` is set on the host, `@starness/acp` can route Claude, Codex, Gemini, and OpenCode child processes through that gateway. When `STARNESS_AI_GATEWAY_TOKEN` is also set, the runtime shields the real token behind a per-turn `127.0.0.1` loopback proxy (handing the child an ephemeral turn token and injecting the real token plus `X-Starness-*` headers before forwarding upstream).
- Claude receives `ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY`.
- Codex receives `OPENAI_API_KEY` and `-c model_provider="starness"` HTTP Responses flags unless `args` already sets `model_provider=`.
- Gemini receives `GOOGLE_GEMINI_BASE_URL`, `GEMINI_API_KEY`, and `GEMINI_CLI_TRUST_WORKSPACE=true`.
- OpenCode receives `OPENCODE_CONFIG_CONTENT` JSON configuring `anthropic`, `openai`, `google`, `mistral`, and `fireworks-ai` `baseURL` and `apiKey` options.
- `billing = "subscription"` and `billing = "local"` never inject gateway credentials. `billing = "api"` always injects gateway credentials unless `agent.env` supplies a BYOK key. `billing = "auto"` (default) skips gateway injection when BYOK keys or canonical subscription credentials (`CLAUDE_CODE_OAUTH_TOKEN` / `~/.claude/.credentials.json`, `~/.codex/auth.json` OAuth tokens, `~/.gemini/oauth_creds.json`, `~/.local/share/opencode/auth.json`) are present, and otherwise routes through the gateway with a progress log noting the fallback.

---

## 4. `@starness/mcp` — Deterministic MCP Client Calls

**When & Why:** Use when a state should call a specific tool on an external MCP server directly (no LLM in the loop) — e.g., fetching a Linear/GitHub issue before an LLM step or writing results back after approval.

```python
load("@starness/mcp", "McpServer", "invoke_mcp", "mcp_http_server", "mcp_stdio_server")

tracker = mcp_http_server(
    id = "tracker",
    url = "http://127.0.0.1:9000/mcp",
    headers = {"Authorization": secret("TRACKER_TOKEN", prefix = "Bearer ")},
)
# Or stdio: mcp_stdio_server(id = "gh", command = "npx", args = ["-y", "@modelcontextprotocol/server-github"])

invoke_mcp(
    server = tracker,
    tool = "get_issue",
    arguments = lambda ctx: {"id": ctx.issue_id},
    check_tool_error = True,
    on_done = ...,  # ev["output"] -> {"tool": str, "is_error": bool, "text": str, "data": Any, "content": list, "media_parts": list, "structured_content": Any} (scalar strings stay strings in `data`)
    on_error = S.failed,
)
```

---

## 5. `@starness/http` & `@starness/exec` — Deterministic I/O

### `@starness/http`
```python
load("@starness/http", "HttpMethod", "HttpRequest", "http_request", "invoke_http")

invoke_http(
    request = lambda ctx: http_request(
        method = HttpMethod.POST,
        url = ctx.webhook_url,
        headers = {"Authorization": secret("API_TOKEN", prefix = "Bearer ")},
        json = {"status": "ok"},
        timeout_ms = 15000,
    ),
    on_done = ...,  # ev["output"] -> {"status": int, "ok": bool, "headers": dict, "content_type": str|None, "media_kind": "empty"|"json"|"text"|"binary", "body": Any, "body_base64"?: str}
    on_error = S.failed,
)
```

### `@starness/exec`
Subprocesses are killed automatically (`kill_on_drop`) if the state exits or is interrupted. Set `check = False` when you want non-zero exit codes delivered to `on_done` (e.g., passing `bash` tool stderr back to an LLM) instead of `on_error`.

```python
load("@starness/exec", "ExecSpec", "exec_spec", "invoke_cmd")

invoke_cmd(
    cmd = lambda ctx: exec_spec(
        cmd = ["sh", "-c", ctx.command],
        cwd = ctx.cwd if ctx.cwd != "" else None,
        env = {"TOKEN": secret("DEPLOY_TOKEN", optional = True)},
        timeout_ms = 60000,
        check = True,
    ),
    on_done = ...,  # ev["output"] -> {"code": int, "stdout": str, "stderr": str}
    on_error = S.failed,
)
```

---

## 6. `@starness/secrets` — Late-Bound Secret Resolution & Scrubbing

**When & Why:** Keeps plaintext credentials out of `.star` files, machine `context`, SQLite snapshots, JSONL traces, and error messages. Secrets resolve only at the moment an `invoke` runs and are zeroized on drop and scrubbed as `<secret:NAME>`.

```python
load("@starness/secrets", "SecretSource", "secret")

secret("OPENAI_API_KEY")                                                        # env var (default)
secret("/run/secrets/db_pass", source = SecretSource.file)                      # file on disk
secret("PROD_TOKEN", source = SecretSource.keychain, service = "starness", prefix = "Bearer ", optional = False)
```

---

## 7. External UI View-Sheets (`*.ui.json` via `--ui`)

**When & Why:** `.star` statecharts stay **100% headless** with zero UI coupling. To attach rich human-in-the-loop interfaces to the embedded Web Studio (`starness serve --ui`) and fullscreen Ratatui TUI (`starness run -i --ui`), pair your workflow with an external `*.ui.json` `json-render` view-sheet (or build a custom UI by observing `TraceHub` / SSE `/trace` and posting to `/events`). Without `--ui`, both Web Studio and TUI automatically fall back to a zero-config `allowed_events` picker.

`starness check <file.star> --ui <file.ui.json>` statically verifies every state key in `views` and every action event (`event`, `approve_event`, `revise_event`, `confirm_event`, `cancel_event`) in `views` and `tag_views` against outgoing `on` transitions (respecting `forbid`).

```json
{
  "machine": "plan_review",
  "views": {
    "human_review": {
      "root": "root",
      "elements": {
        "root": { "type": "Stack", "props": { "direction": "vertical" }, "children": ["review"] },
        "review": {
          "type": "MarkdownReview",
          "props": {
            "title": "Implementation Plan",
            "markdown": { "$state": "/plan" },
            "agent_notes": { "$state": "/notes" },
            "comments_path": "/draft_comments",
            "approve_event": "APPROVE",
            "revise_event": "REQUEST_CHANGES"
          }
        }
      }
    }
  },
  "tag_views": {
    "generative_gate": { "$state": "/generated_ui" }
  }
}
```

---

## `@starness/clock` — Deterministic Wall-Clock Time

Read current time in-process via `EngineClock` instead of shelling out to `date`:
- `invoke_clock(id = None, tz = "UTC", on_done = None, on_error = None) -> Invoke` (`tz` accepts `"UTC"`, `"Z"`, fixed RFC 3339 numeric offsets `+HH:MM`/`-HH:MM`/`+HHMM`/`-HHMM`, or `lambda ctx: ...`). Static `tz` strings are validated during `starness check`; IANA zone names fail explicitly.
- `clock_result(event) -> ClockResult(epoch_ms, rfc3339, tz)` (preserves `-00:00` per RFC 3339 §4.3).
- Runs automatically against `SimulatedClock` in `@starness/test` with no `mock(...)` required, and propagates `exec.clock()` into child `invoke_statechart` calls.

---

## `@starness/test` — Deterministic Offline Testing

Write `*_test.star` files that `load(...)` your `StateChart` and verify every branch, retry loop, timer, artifact validator, and human-in-the-loop transition with **zero network/process I/O**.

- **Containers:** `suite(machine, stubs = [], scenarios = [])`, `scenario(name, context = {}, stubs = [], steps = [], expect = [], max_transitions = 256)`, `stub_sequence(target, items, repeat_last = False)`
- **Domain Stubs (pure data — zero matchers):**
  - `stub_decision(target, answers = {...}, respond = None, error = None)` + `decision_answer(answer, prob = 1.0, rationale = "", refused = False, confidence = None)`
  - `stub_llm(target, text = "", output = None, tool_calls = [], usage = ..., respond = None, error = None)`
  - `stub_agent(target, text = "", artifacts = {}, respond = None, error = None)` — runs production `artifact_tool` schema, `required = True`, and `validate` checks!
  - `stub_cmd(target, exit_code = 0, stdout = "", stderr = "", respond = None, error = None)` — respects `check = True/False`
  - `stub_mcp(target, tool = None, result = {}, is_error = False, respond = None, error = None)` — target by `StateId` or `(server_id, tool = "...")`
  - `stub_http(target, status = 200, json = None, body = "", headers = {}, respond = None, error = None)`
- **Steps:** `send_event(event, payload = {})`, `advance_time("30s")` (`ms`/`s`/`m`/`h`/`d` or int ms), `assert_state(state_or_list)`
- **Expectations:** `assert_terminal(S.done)`, `assert_quiescent(S.waiting)`, `assert_visited([...], exact = False)`, `assert_not_visited([...])`, `assert_context(**fields)`, `assert_context_where(pred, label = "")`, `assert_output(expected)`, `assert_invoked(target, tool = None, times = None, check = lambda call: ..., label = "")`
- **Structural addressing:** target atomic states via `S.my_state`, parallel branches/agents/batch items via `"claude"` or scoped `"S.reviewing.claude"`, and MCP tools via `("github", tool = "get_pr")`. Unstubbed invokes abort the scenario immediately (`UnstubbedInvoke`).
- **Static checks in `starness check`:** validates target existence & kind compatibility, `artifact_tool` schemas, `invoke_decision` question keys, `context` record fields, state IDs, and handled `send_event` names ahead of time.

```bash
starness check examples/04_coding_review_acp_test.star
starness test examples/ --json
starness test examples/04_coding_review_acp_test.star --filter missing_required
```

---

## 9. `@starness/eval` — Live Budgeted Evals & Harbor ATIF Output

Use `@starness/eval` in `*_eval.star` files to evaluate live workflow quality (`pass@k`, grader scores, latency, and USD cost) with Harbor-compatible `reward.json` and ATIF `trajectory.json` artifacts.

- **Suite container:** `eval_suite(machine = chart, dataset = ..., trials = 1, concurrency = 4, max_cost_usd = None, trial_max_cost_usd = None, graders = [...], name = None)`
- **Datasets:**
  - Inline: `[eval_case(name, context = {}, events = [], expected = {}, tags = []), ...]` (use `send_event(ev, payload)` for interactive workflows)
  - JSONL: `jsonl_dataset("cases.jsonl", instruction_key = None)`
  - Harbor task directory: `harbor_dataset("tasks/", context_key = "instruction", event = None, event_field = "text")`
- **Graders:**
  - `grade_final_state(name = "final_state", target = S.done, weight = 1.0)` — statically validated against `machine` during `starness check`
  - `grade_fn(name, lambda run: grade_result(score, feedback), weight = 1.0)` — deterministic Starlark grader (also accepts `bool` or `float`)
  - `grade_decide(name, question, provider = jev(), evidence = lambda run: ..., threshold = 0.5, weight = 1.0)` — calibrated `@starness/decide` judge
  - `grade_llm(name, prompt = lambda run: ..., model = "claude-haiku-5-5", system = None, weight = 1.0)` — structured `{score, feedback}` LLM rubric judge

```bash
starness check examples/05_budget_fallback_eval.star
starness eval examples/05_budget_fallback_eval.star --out .starness/evals/baseline --json
starness eval examples/05_budget_fallback_eval.star --context '{"model":"gpt-6-luna"}' --compare .starness/evals/baseline/summary.json
```
