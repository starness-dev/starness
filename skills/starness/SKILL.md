---
name: starness
description: Design, write, verify, test, diagram, and operate typed Starlark workflows, AI agents, and coding harnesses with `starness`. Use whenever creating or editing `.star` statechart or `*_test.star` files, choosing between `@starness/{decide,llm,acp,mcp,http,exec,secrets,test}`, debugging `starness check` / `test` / `run` / `diagram` output, or hosting workflows with `starness serve`.
---

# Starness Coding & Architecture Playbook

Starness lets you declare AI workflows, agents, and harnesses as **statically typechecked hierarchical state machines** in Starlark (a deterministic subset of Python). Every `.star` file is parsed, typechecked, and graph-verified before a single token, subprocess, or HTTP request executes.

## 0. Ensure `starness` Is Installed

Check `command -v starness`. If missing:
- Inside a local checkout: `cargo install --path bins/starness-cli` (or run `cargo run -q -p starness-cli -- ...`).
- Homebrew: `brew install starness-dev/tap/starness`
- Shell installer: `curl -fsSL https://github.com/starness-dev/starness/releases/latest/download/install.sh | sh`
- From Git: `cargo install --git https://github.com/starness-dev/starness starness-cli`.

---

## 1. How to Design a Starness Workflow

Follow this 4-step design sequence before writing code:

### Step 1: Shape the Control Flow with Hierarchical States
Do not flatten complex workflows into a giant list of unrelated states with duplicated error/cancel edges. Pick the state node that matches the shape of the problem:
- **`state(...)`** — One atomic step (wait for an external event, or run one `invoke` and branch on `on_done` / `on_error`).
- **`compound_state(...)`** — Group a multi-step sub-workflow (e.g., `working { thinking <-> acting }` or `rolling_out { canary -> baking -> promoting }`). Put shared `INTERRUPT`, `CANCEL`, or `PAUSE` transitions **once** on the parent `compound_state`; exiting it automatically cancels whichever child `invoke` or `after` timer is active.
- **`parallel_state(...)`** — Run independent branches concurrently (e.g., 3 coding harnesses reviewing a PR for quorum, or smoke tests + security scan). Pass single-invoke branches concisely via `branches = { "claude": invoke_agent(...), ... }` (which synthesizes `<branch>_run -> <branch>_done` automatically), or full multi-step regions via `states = { ... }`; the parent's `on_done` fires automatically once **every** region completes.
- **`shallow_history()` / `deep_history()`** — Support pause/resume. Transition out of a `compound_state` to `paused`, then transition back to its history node to resume in the exact substate you left off.
- **`final_state(output = ...)`** — Terminal outcome (`published`, `resolved`, `aborted`, `failed`). Supports static JSON/`dict`, static `Record`, or dynamic callable `output = lambda ctx: OutputRecord(...)` (with optional `output_type = OutputRecord`).

> Read [`references/statecharts.md`](references/statecharts.md) for complete patterns on `compound_state`, `parallel_state`, history, `after` exponential backoff, guards, actions, and multi-file `load(...)`.

### Step 2: Pick the Right Execution Tier per State
Never use a heavyweight autonomous agent for work that belongs to a lighter, faster, or deterministic tier:

| Need | Module | Why |
| :--- | :--- | :--- |
| Yes/no gate, enum routing, urgency score | `@starness/decide` | Fast, calibrated probabilities (`is_yes`, `prob`, `refused`) with clean human fallback when uncertain |
| Text synthesis, typed `Record` extraction, custom multi-turn tool loop | `@starness/llm` | Direct provider-neutral LLM calls with constrained-decoding `schema = MyRecord`, native `tool_def`s, attachments, and prompt caching |
| Multi-step repo editing / autonomous coding | `@starness/acp` | Delegates to Claude Code, Codex, Antigravity, or any ACP v1 harness with typed `read_tool` / `artifact_tool` MCP handoffs |
| External tool server | `@starness/mcp` | Deterministic MCP tool calls over `stdio` or Streamable HTTP |
| REST API / webhook | `@starness/http` | Async HTTP/JSON requests cancelled automatically on state exit |
| Shell command / build / test / CLI | `@starness/exec` | Subprocess execution with automatic `kill_on_drop` cancellation on state exit |
| Wall-clock timestamp (`epoch_ms`, `rfc3339`) | `@starness/clock` | In-process `EngineClock` read (never shell out to `date`); deterministic under `SimulatedClock` in `@starness/test` |
| Dynamic parallel tool/service fan-out | `invoke_all` / `batch_item` *(prelude)* | Bounded-concurrency fan-out over mixed `exec`, `http`, `mcp`, and `statechart_spec` items with per-item `{id, ok, output, error}` isolation, deterministic ordering, and one-shot `INTERRUPT` cancellation |
| Vertical multi-statechart composition | `invoke_statechart` / `@starness/statechart` | In-process child `.star` statechart invocation with statically checked `Record` inputs, typed `final_state` outputs (`statechart_output` / `statechart_final_state`), per-child usage & timing (`statechart_usage` / `statechart_duration_ms`), automatic `kill_on_drop` cancellation, parent-child USD budget roll-up, and correlated nested traces |
| Human-in-the-loop UI (Web & TUI) | Built-in `/ui` + optional `*.ui.json` | Keep `.star` files 100% pure headless statecharts; declare typed `events = { Event: PayloadRecord }` on `statechart(...)` so `/ui` renders desktop + mobile forms automatically with zero config, and attach optional thin `*.ui.json` overrides (`--ui`) only when a state needs `Conversation`, `MarkdownReview`, `DiffReview`, or TUI widgets |
| API keys & tokens | `@starness/secrets` | Late-bound `env` / `file` / OS `keychain` secrets scrubbed as `<secret:NAME>` from traces & errors |
| Deterministic offline tests | `@starness/test` | Sealed, pure-data stubs for all 7 effect domains (`decide`, `llm`, `acp`, `exec`, `mcp`, `http`, `statechart`) + `invoke_all`, `real_statechart = True` integration mode, virtual clock (`advance_time`), and static validation in `starness check` / `starness test` |
| Live budgeted evals & ATIF | `@starness/eval` | Live multi-trial eval suites over inline, JSONL, or Harbor datasets with `grade_fn`/`grade_decide`/`grade_llm`, USD caps, `--compare`, and Harbor-compatible `reward.json` + ATIF `trajectory.json` |

> Read [`references/modules.md`](references/modules.md) for when, why, and how to use each `@starness/*` module with full idioms and signatures.

### Step 3: Write Typed, Immutable Starlark
Structure every `.star` file so the statechart is immediately readable near the top:
1. `load("@starness/...", ...)` imports (and shared local modules via `load("types.star", ...)`).
2. Typed data declarations: `enum(...)` for events/categories, `record(...)` for context, **event payloads** (`events = { ... }` on `statechart(...)`), and structured LLM/tool schemas, and `state_space(...)` for all `StateId`s. Always declare `events = { ... }` for every external event that carries a payload so `starness serve` and the zero-config `/ui` render typed forms automatically.
3. For workflows with many helpers, put `def build_chart() -> StateChart: return statechart(...)` right here so readers see the full statechart first, followed by pure helper `def`s (guards, reducers, input builders), ending with `chart: StateChart = build_chart()`. (For short workflows with no helpers, assign `chart: StateChart = statechart(...)` directly — any single exported `StateChart` is auto-discovered.)

```python
load("@starness/llm", "invoke_llm", "llm_structured")

Verdict = record(approved = bool, summary = str)
Ctx = record(diff = field(str, ""), summary = field(str, ""), reason = field(str, ""))
S = state_space("reviewing", "awaiting_human", "done", "failed")

def save_verdict(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, summary = llm_structured(ev, Verdict).summary)

chart: StateChart = statechart(
    id = "pr_gate",
    initial = S.reviewing,
    context = Ctx(),
    states = {
        S.reviewing: state(
            invoke = invoke_llm(
                model = "gpt-6-luna",
                prompt = lambda ctx: "Review:\n" + ctx.diff,
                schema = Verdict,
                on_done = [
                    outcome(target = S.done, guard = lambda _c, ev: llm_structured(ev, Verdict).approved, assign = save_verdict),
                    outcome(target = S.awaiting_human, assign = save_verdict),
                ],
                on_error = outcome(target = S.failed, assign = lambda ctx, ev: update(ctx, reason = str(ev.get("error", "")))),
            ),
        ),
        S.awaiting_human: state(on = [transition(event = "APPROVE", target = S.done)]),
        S.done: final_state(output = {"status": "done"}),
        S.failed: final_state(output = {"status": "failed"}),
    },
)
```

### Step 4: Run the Verification Loop (Zero I/O First)
Always verify before executing any external calls:
1. **`starness check <file.star>`** — Static typecheck, graph reachability, dangling `StateId`s, duplicate MCP tools, `secret(...)`-in-`context` check, and `@starness/test` / `@starness/eval` validation (use `--no-tests` / `--no-evals` to skip when checking globs). Fix every error here first.
2. **`starness test <file_test.star>`** — Run deterministic offline `@starness/test` scenarios (sealed stubs, `stub_sequence`, virtual clock `advance_time`, post-run `expect` assertions) with zero API spend.
3. **`starness diagram <file.star>`** — Inspect the Mermaid `stateDiagram-v2` to confirm hierarchy, parallel regions, `on_done`/`on_error` branches, and terminal states match intent.
4. **`starness run <file.star> --trace -`** (add `--context '{...}'`, `--events-stdin`, or `--atif trajectory.json` for Harbor ATIF export) — Inspect lossless JSONL trace records (`started`, `transition`, `service_started`, `service_progress`, `service_finished`).
5. **`starness eval <file_eval.star> --out <dir>`** *(optional, live)* — Run budgeted `@starness/eval` suites over inline, JSONL, or Harbor task datasets and compare regressions with `--compare baseline/summary.json`.

### Step 5: Deploy & Operate on Starness Cloud (Six-Step Loop)
When deploying verified `.star` workflows to Starness Cloud, use the `schema_version: 1` `--json` contract end to end:
1. **`starness check <file.star> --json`** — Verify types, graph reachability, and secret isolation with zero I/O.
2. **`starness test <file_test.star> --json`** — Run deterministic offline tests before touching remote state.
3. **`starness cloud status --json`** — Confirm organization, wallet balance, and target workspace. If unauthenticated, run `starness login` interactively (distinct from `starness auth` for MCP OAuth 2.1) or set `STARNESS_CLOUD_TOKEN` in non-interactive shells.
4. **`starness cloud deploy <file.star> --json`** (alias: `starness deploy`) — Bundles the entry `.star` file, transitive local `load(...)` modules, and sibling `.ui.json`. If deploy exits `1` with `error: "missing_secrets"` (`status: 422`), give the user the returned `secrets_url` so they can enter secret values directly in the browser without exposing plaintext to the terminal (or store from an existing env var via `starness cloud secrets set <NAME> --from-env <ENV_VAR>`), then re-run deploy.
5. **`starness cloud run <statechart> --input '{...}' --json`** — Start a remote instance and stream statechart milestones until `waiting` or terminal (`--until final|<state>`, `--detach`, `--json --stream`), returning `instance_url`, `accepted_events`, and `usage`.
6. **`starness cloud send` / `logs` / `exec` / `console`** — Dispatch external events (`cloud send <machine> <id> <EVENT>`), inspect paged JSONL or live SSE traces (`cloud logs <machine> <id> [--after N] [-f] --json`), run one-shot workspace commands (`cloud exec -- <cmd...>`), or open an interactive remote terminal (`starness console`).

> Read [`references/serve-and-ops.md`](references/serve-and-ops.md) when operating Starness Cloud workspaces, hosting self-managed HTTP/SSE daemons with `starness serve --db`, or exposing a workflow via `starness acp`.

---

## 2. Golden Rules (Prevent 95% of Errors)

1. **Never pass raw strings as state targets** — Always use `S.my_state` from `state_space(...)` or `state_id(...)`; raw strings fail static typecheck before evaluation.
2. **Never mutate `ctx` in place** — Starlark values are immutable. Always return `update(ctx, field = new_val)` from `assign` reducers.
3. **Never place `secret(...)` inside `statechart(context = ...)`** — `starness check` rejects it so credentials can never leak into SQLite snapshots or traces. Pass `secret(...)` only in runtime I/O fields (`api_key`, `headers`, `env`, `account_id`).
4. **Always declare `events = { ... }` on `statechart(...)`** — Map every external `on` event to a `record(...)` payload type (or `None` for zero-payload signals like `INTERRUPT` or `APPROVE`). This enables static event checks, runtime `POST /events` validation, agent discovery via `accepted_events`, and zero-config typed forms in `/ui`.
4. **Always capture `on_error` into `ctx.error` and surface it in the UI** — Unhandled service errors terminate the actor; route `on_error` to a retry/fallback state or `S.failed` with `assign = lambda ctx, ev: update(ctx, error = str(ev.get("error", "")))`, and include a `"failed"` danger `Alert` view in `.ui.json` so failures are never silent.
5. **Use typed `LlmMessage` / `LlmAttachment` and `assistant_msg(ev)`** — Declare `messages = field(list[LlmMessage], [])` (not `list[dict]`), convert uploaded/dropped files with `attachments_from(ev.get("files", []))`, and always round-trip assistant turns via `assistant_msg(ev)` to preserve tool calls, reasoning blocks, and thought signatures losslessly.
6. **Pass the full `ToolCall` to `tool_result(call, content, is_error=...)`** — Passing `call` (from `llm_tool_call(ev)` / `llm_tool_calls(ev)`) populates both `call_id` (OpenAI/Anthropic) and `fn_name` (required by Gemini). Set `is_error = True` on failed tool executions instead of embedding `"error"` keys in payload dicts.
7. **Keep UI bindings explicit & declarative** — Read the exact event key configured by `PromptInput.field_name` (e.g. `ev.get("text", "")`, no guessing), opt into drag-and-drop uploads with `PromptInput.allow_attachments: true` (payload key `PromptInput.files_field`, default `"files"`), and bind hotkeys declaratively via `Button.shortcut` (e.g. `"Esc"`).
8. **Always name guards/reducers for readability** — Named `def` functions show up cleanly in `starness diagram` (`[has_quorum] / assign tally`) instead of generic `[lambda]`.
9. **Rely on built-in tracing for logging & auditing** — Every run automatically records transitions, service inputs/outputs (with secrets scrubbed), and errors in JSONL traces (`--trace`) and SQLite (`starness serve`). Do not add extra audit/logging states or Slack/DB audit webhooks just to record execution history.
10. **Make models, decision providers, and ACP agents configurable at start time — and look them up with `starness models list`** — Avoid hardcoding a single model, provider, or coding harness in states, and never guess model IDs from memory. Run `starness models list` (e.g. `--capability structured_output`) for LLM models and `starness models list --type decision` for `@starness/decide` models. Put defaults in `Ctx` (`model = field(str, "gpt-6-luna")`, `decision_model = field(str, "gpt-6-luna")`, `builder = field(str, "claude")`, `reviewer = field(str, "codex")`, `cwd = field(str, "")`) and resolve them dynamically: `invoke_llm(model = lambda ctx: ctx.model)`, `invoke_decision(provider = lambda ctx: ctx.decision_model)` (auto-infers OpenAI / Gemini / OpenRouter), and `invoke_agent(agent = lambda ctx: agent_spec(ctx.builder, read_only = ..., cwd = ctx.cwd or None))` so users can swap models or harnesses via `--context` without editing `.star` files. Note: `starness check` and the runtime reject known non-decision chat models (e.g. `gpt-5.4-mini`) in `@starness/decide` and pure decision/non-chat models (e.g. `typesafe/jev-1.14`) in `@starness/llm` unless a custom `endpoint` is set.
11. **Prefer pure Starlark first; keep `@starness/exec` portable** — Do JSON parsing (`json.decode` / `json.encode`), filtering, and data shaping in pure Starlark first. Fall back to `@starness/exec` only for actual I/O or external CLIs, using portable POSIX commands or real project CLIs rather than non-portable inline `python3 -c` / `node -e` glue scripts.
